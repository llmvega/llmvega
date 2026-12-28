//! OpenTelemetry log records over OTLP/HTTP with protobuf, to `<endpoint>/v1/logs`. Each request is
//! one record: its body names the call, and its attributes follow the GenAI semantic conventions
//! where they have a name for something, and `llmvega.*` otherwise. The record carries the
//! request's trace, so a backend can join it to the request's spans.

use std::collections::BTreeMap;

use async_trait::async_trait;
use opentelemetry_proto::tonic::{
    collector::logs::v1::ExportLogsServiceRequest,
    common::v1::{AnyValue, InstrumentationScope, KeyValue, any_value::Value as Any},
    logs::v1::{LogRecord, ResourceLogs, ScopeLogs, SeverityNumber},
    resource::v1::Resource,
};
use prost::Message;
use reqwest::header::HeaderMap;

use crate::{
    LogEvent,
    exporter::{ExportError, Exporter, http_client},
    webhook::header_map,
};

const KIND: &str = "otlp";

pub struct OtlpExporter {
    http: reqwest::Client,
    url: reqwest::Url,
    headers: HeaderMap,
}

impl OtlpExporter {
    pub fn new(endpoint: &str, headers: &BTreeMap<String, String>) -> Result<Self, String> {
        let base = endpoint.trim_end_matches('/');
        let url = reqwest::Url::parse(&format!("{base}/v1/logs"))
            .map_err(|_| "otlp: the endpoint is not valid".to_string())?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err("otlp: the endpoint must be http(s)".into());
        }
        Ok(Self { http: http_client(), url, headers: header_map(KIND, headers)? })
    }
}

fn text(key: &str, value: impl Into<String>) -> KeyValue {
    KeyValue { key: key.into(), key_strindex: 0, value: Some(AnyValue { value: Some(Any::StringValue(value.into())) }) }
}

fn int(key: &str, value: u64) -> KeyValue {
    KeyValue {
        key: key.into(),
        key_strindex: 0,
        value: Some(AnyValue { value: Some(Any::IntValue(i64::try_from(value).unwrap_or(i64::MAX))) }),
    }
}

fn boolean(key: &str, value: bool) -> KeyValue {
    KeyValue { key: key.into(), key_strindex: 0, value: Some(AnyValue { value: Some(Any::BoolValue(value)) }) }
}

fn nanos(at: chrono::DateTime<chrono::Utc>) -> u64 {
    at.timestamp_nanos_opt().and_then(|n| u64::try_from(n).ok()).unwrap_or(0)
}

/// The record for one request.
pub fn record(event: &LogEvent) -> LogRecord {
    let mut attributes = vec![
        text("llmvega.schema", &event.schema),
        text("llmvega.request_id", event.request_id.to_string()),
        text("llmvega.call_type", &event.call_type),
        text("llmvega.status", &event.status),
        int("http.response.status_code", u64::from(event.http_status)),
        int("llmvega.duration_ms", event.duration_ms),
        int("llmvega.attempts", u64::from(event.attempts)),
        boolean("llmvega.stream", event.stream),
        int("gen_ai.usage.input_tokens", event.usage.prompt_tokens),
        int("gen_ai.usage.output_tokens", event.usage.completion_tokens),
        int("llmvega.usage.cache_read_tokens", event.usage.cache_read_tokens),
        int("llmvega.usage.cache_write_tokens", event.usage.cache_write_tokens),
        int("llmvega.usage.reasoning_tokens", event.usage.reasoning_tokens),
        boolean("llmvega.usage.estimated", event.usage.estimated),
        boolean("llmvega.cache.hit", event.cache.hit),
    ];
    let optional = [
        ("gen_ai.request.model", event.model.requested.as_deref()),
        ("gen_ai.response.model", event.model.upstream.as_deref()),
        ("gen_ai.system", event.model.provider.as_deref()),
        ("llmvega.model_group", event.model.group.as_deref()),
        ("llmvega.deployment", event.model.deployment.as_deref()),
        ("llmvega.cost", event.cost.as_deref()),
        ("error.type", event.error.as_ref().and_then(|e| e.code.as_deref())),
        ("llmvega.error.message", event.error.as_ref().and_then(|e| e.message.as_deref())),
        ("llmvega.end_user", event.attribution.end_user.as_deref()),
        ("llmvega.session_id", event.attribution.session_id.as_deref()),
        ("client.address", event.client_ip.as_deref()),
    ];
    attributes.extend(optional.into_iter().filter_map(|(key, value)| value.map(|v| text(key, v))));
    let ids = [
        ("llmvega.api_key_id", event.attribution.api_key_id),
        ("llmvega.user_id", event.attribution.user_id),
        ("llmvega.team_id", event.attribution.team_id),
        ("llmvega.project_id", event.attribution.project_id),
        ("llmvega.organization_id", event.attribution.organization_id),
    ];
    attributes.extend(ids.into_iter().filter_map(|(key, id)| id.map(|id| text(key, id.to_string()))));
    if let Some(ttft) = event.time_to_first_token_ms {
        attributes.push(int("llmvega.time_to_first_token_ms", ttft));
    }
    if !event.attribution.tags.is_empty() {
        let tags =
            event.attribution.tags.iter().map(|t| AnyValue { value: Some(Any::StringValue(t.clone())) }).collect();
        attributes.push(KeyValue {
            key: "llmvega.tags".into(),
            key_strindex: 0,
            value: Some(AnyValue {
                value: Some(Any::ArrayValue(opentelemetry_proto::tonic::common::v1::ArrayValue { values: tags })),
            }),
        });
    }
    for (key, body) in [("llmvega.request_body", &event.request_body), ("llmvega.response_body", &event.response_body)]
    {
        if let Some(body) = body {
            attributes.push(text(key, body.to_string()));
        }
    }
    if event.test {
        attributes.push(boolean("llmvega.test", true));
    }
    let failed = event.status != "success";
    let model = event.model.requested.as_deref().unwrap_or("-");
    LogRecord {
        time_unix_nano: nanos(event.ended_at),
        observed_time_unix_nano: nanos(event.ended_at),
        severity_number: if failed { SeverityNumber::Error } else { SeverityNumber::Info } as i32,
        severity_text: if failed { "ERROR" } else { "INFO" }.into(),
        body: Some(AnyValue {
            value: Some(Any::StringValue(format!(
                "{} {model} {} {}",
                event.call_type, event.status, event.http_status
            ))),
        }),
        attributes,
        trace_id: event
            .trace_id
            .as_deref()
            .and_then(|t| hex::decode(t).ok())
            .filter(|t| t.len() == 16)
            .unwrap_or_default(),
        event_name: "llmvega.request".into(),
        ..Default::default()
    }
}

/// The whole request for a batch.
pub fn batch(events: &[LogEvent]) -> ExportLogsServiceRequest {
    ExportLogsServiceRequest {
        resource_logs: vec![ResourceLogs {
            resource: Some(Resource { attributes: vec![text("service.name", "llmvega")], ..Default::default() }),
            scope_logs: vec![ScopeLogs {
                scope: Some(InstrumentationScope {
                    name: "llmvega.requests".into(),
                    version: env!("CARGO_PKG_VERSION").into(),
                    ..Default::default()
                }),
                log_records: events.iter().map(record).collect(),
                ..Default::default()
            }],
            ..Default::default()
        }],
    }
}

#[async_trait]
impl Exporter for OtlpExporter {
    fn kind(&self) -> &'static str {
        KIND
    }

    async fn export(&self, events: &[LogEvent]) -> Result<(), ExportError> {
        let body = batch(events).encode_to_vec();
        let response = self
            .http
            .post(self.url.clone())
            .headers(self.headers.clone())
            .header(reqwest::header::CONTENT_TYPE, "application/x-protobuf")
            .body(body)
            .send()
            .await
            .map_err(|e| ExportError::from_request(KIND, &e))?;
        if response.status().is_success() { Ok(()) } else { Err(ExportError::from_status(KIND, response.status())) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value<'a>(record: &'a LogRecord, key: &str) -> Option<&'a Any> {
        record.attributes.iter().find(|a| a.key == key).and_then(|a| a.value.as_ref()?.value.as_ref())
    }

    #[test]
    fn a_record_carries_the_request_and_its_trace() {
        let mut event = LogEvent::test_event();
        event.trace_id = Some("4bf92f3577b34da6a3ce929d0e0e4736".into());
        event.model.requested = Some("gpt".into());
        event.usage.prompt_tokens = 12;
        event.status = "provider_error".into();
        let record = record(&event);
        assert_eq!(hex::encode(&record.trace_id), "4bf92f3577b34da6a3ce929d0e0e4736");
        assert_eq!(record.severity_number, SeverityNumber::Error as i32);
        assert_eq!(value(&record, "gen_ai.request.model"), Some(&Any::StringValue("gpt".into())));
        assert_eq!(value(&record, "gen_ai.usage.input_tokens"), Some(&Any::IntValue(12)));
        assert_eq!(value(&record, "llmvega.test"), Some(&Any::BoolValue(true)));
        // A malformed trace id is left out rather than sent wrong.
        event.trace_id = Some("not-hex".into());
        assert!(super::record(&event).trace_id.is_empty());
        // And a batch decodes as the collector would read it.
        let decoded =
            ExportLogsServiceRequest::decode(batch(&[event.clone(), event]).encode_to_vec().as_slice()).unwrap();
        assert_eq!(decoded.resource_logs[0].scope_logs[0].log_records.len(), 2);
    }
}
