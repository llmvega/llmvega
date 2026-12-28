//! The one payload every exporter receives (ARCHITECTURE.md §11): a finished request as it went on
//! the record, in a versioned shape that changes only by adding fields.

use chrono::{DateTime, Utc};
use lv_store::UsageEvent;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

/// Names the shape of [`LogEvent`]. A change that removes or alters a field gets a new version.
pub const SCHEMA: &str = "llmvega.request.v1";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LogEvent {
    pub schema: String,
    pub request_id: Uuid,
    /// Sent by a test of the destination, not by a request.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub test: bool,
    pub started_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_token_at: Option<DateTime<Utc>>,
    pub ended_at: DateTime<Utc>,
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_to_first_token_ms: Option<u64>,
    pub call_type: String,
    /// `success` or what kind of failure.
    pub status: String,
    pub http_status: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<LogError>,
    pub model: LogModel,
    pub attempts: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fallbacks: Vec<String>,
    pub stream: bool,
    pub usage: LogUsage,
    /// In the gateway's currency, as a decimal string so nothing is lost to floating point.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_breakdown: Option<Value>,
    pub cache: LogCache,
    pub attribution: LogAttribution,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_ip: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_body: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_body: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LogError {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// Only with `usage.store_error_messages`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LogModel {
    /// What the caller asked for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// What the provider was asked for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployment: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LogUsage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub reasoning_tokens: u64,
    /// Counted by the gateway because the provider did not say.
    pub estimated: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LogCache {
    pub hit: bool,
    pub saved_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saved_cost: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LogAttribution {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organization_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_user: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

/// What a destination is allowed to see.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Redaction {
    pub include_bodies: bool,
    pub redact_identities: bool,
}

fn millis_between(from: DateTime<Utc>, to: DateTime<Utc>) -> u64 {
    u64::try_from((to - from).num_milliseconds()).unwrap_or(0)
}

impl LogEvent {
    /// The event as `redaction` lets a destination see it.
    pub fn from_usage(event: &UsageEvent, redaction: Redaction) -> Self {
        let failed = event.status != "success";
        let mut out = Self {
            schema: SCHEMA.to_string(),
            request_id: event.request_id,
            test: false,
            started_at: event.started_at,
            first_token_at: event.first_token_at,
            ended_at: event.ended_at,
            duration_ms: millis_between(event.started_at, event.ended_at),
            time_to_first_token_ms: event.first_token_at.map(|at| millis_between(event.started_at, at)),
            call_type: event.call_type.clone(),
            status: event.status.clone(),
            http_status: event.http_status,
            error: (failed || event.error_code.is_some())
                .then(|| LogError { code: event.error_code.clone(), message: event.error_message.clone() }),
            model: LogModel {
                requested: event.requested_model.clone(),
                group: event.model_group.clone(),
                provider: event.provider.clone(),
                upstream: event.upstream_model.clone(),
                deployment: event.deployment_id.clone(),
            },
            attempts: event.attempts,
            fallbacks: event.fallbacks.clone(),
            stream: event.stream,
            usage: LogUsage {
                prompt_tokens: event.prompt_tokens,
                completion_tokens: event.completion_tokens,
                total_tokens: event.prompt_tokens.saturating_add(event.completion_tokens),
                cache_read_tokens: event.cache_read_tokens,
                cache_write_tokens: event.cache_write_tokens,
                reasoning_tokens: event.reasoning_tokens,
                estimated: event.usage_estimated,
            },
            cost: event.cost.map(|c| c.normalize().to_string()),
            cost_breakdown: event.cost_breakdown.clone(),
            cache: LogCache {
                hit: event.cache_hit,
                saved_tokens: event.saved_tokens,
                saved_cost: event.saved_cost.map(|c| c.normalize().to_string()),
            },
            attribution: LogAttribution {
                api_key_id: event.api_key_id,
                user_id: event.user_id,
                team_id: event.team_id,
                project_id: event.project_id,
                organization_id: event.organization_id,
                end_user: event.end_user.clone(),
                tags: event.tags.clone(),
                session_id: event.session_id.clone(),
            },
            client_ip: event.client_ip.clone(),
            trace_id: event.trace_id.clone(),
            request_body: None,
            response_body: None,
        };
        if redaction.include_bodies {
            out.request_body = event.request_body.clone();
            out.response_body = event.response_body.clone();
        }
        if redaction.redact_identities {
            out.attribution.api_key_id = None;
            out.attribution.user_id = None;
            out.attribution.end_user = None;
            out.client_ip = None;
        }
        out
    }

    /// A made-up request, for checking that a destination takes what is sent to it.
    pub fn test_event() -> Self {
        let now = Utc::now();
        let mut event = Self::from_usage(
            &UsageEvent {
                request_id: Uuid::now_v7(),
                started_at: now,
                ended_at: now,
                call_type: "chat".into(),
                status: "success".into(),
                http_status: 200,
                ..Default::default()
            },
            Redaction::default(),
        );
        event.test = true;
        event
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use rust_decimal::Decimal;
    use serde_json::json;

    use super::*;

    fn usage() -> UsageEvent {
        let started = DateTime::parse_from_rfc3339("2026-11-07T10:00:00Z").unwrap().with_timezone(&Utc);
        UsageEvent {
            request_id: Uuid::now_v7(),
            started_at: started,
            first_token_at: Some(started + chrono::Duration::milliseconds(120)),
            ended_at: started + chrono::Duration::milliseconds(900),
            call_type: "chat".into(),
            status: "success".into(),
            http_status: 200,
            api_key_id: Some(Uuid::now_v7()),
            user_id: Some(Uuid::now_v7()),
            team_id: Some(Uuid::now_v7()),
            end_user: Some("customer-7".into()),
            client_ip: Some("203.0.113.9".into()),
            requested_model: Some("gpt".into()),
            prompt_tokens: 10,
            completion_tokens: 5,
            cost: Some(Decimal::from_str("0.00150").unwrap()),
            request_body: Some(json!({"messages": [{"role": "user", "content": "secret plans"}]})),
            response_body: Some(json!({"choices": []})),
            ..Default::default()
        }
    }

    #[test]
    fn an_event_says_what_happened_in_a_fixed_shape() {
        let event = LogEvent::from_usage(&usage(), Redaction::default());
        assert_eq!(event.schema, SCHEMA);
        assert_eq!(event.duration_ms, 900);
        assert_eq!(event.time_to_first_token_ms, Some(120));
        assert_eq!(event.usage.total_tokens, 15);
        assert_eq!(event.cost.as_deref(), Some("0.0015"));
        assert_eq!(event.error, None, "a success has no error");
        let failed = LogEvent::from_usage(
            &UsageEvent { status: "provider_error".into(), error_code: Some("upstream_500".into()), ..usage() },
            Redaction::default(),
        );
        assert_eq!(failed.error.unwrap().code.as_deref(), Some("upstream_500"));
        // And reads back as it was written.
        let text = serde_json::to_string(&event).unwrap();
        assert_eq!(serde_json::from_str::<LogEvent>(&text).unwrap(), event);
    }

    #[test]
    fn what_was_said_goes_only_where_it_is_allowed() {
        let plain = LogEvent::from_usage(&usage(), Redaction::default());
        assert!(plain.request_body.is_none() && plain.response_body.is_none());
        assert!(!serde_json::to_string(&plain).unwrap().contains("secret plans"));
        let with = LogEvent::from_usage(&usage(), Redaction { include_bodies: true, ..Default::default() });
        assert!(with.request_body.is_some() && with.response_body.is_some());
    }

    #[test]
    fn who_asked_can_be_left_out() {
        let event = usage();
        let out = LogEvent::from_usage(&event, Redaction { redact_identities: true, ..Default::default() });
        let text = serde_json::to_string(&out).unwrap();
        for gone in [event.api_key_id.unwrap().to_string(), event.user_id.unwrap().to_string()] {
            assert!(!text.contains(&gone));
        }
        assert!(!text.contains("customer-7") && !text.contains("203.0.113.9"));
        assert_eq!(out.attribution.team_id, event.team_id, "which team stays, for routing and totals");
    }
}
