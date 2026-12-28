//! Shared upstream error classification.

use std::time::Duration;

use lv_types::{ErrorKind, LvError};

const CONTEXT_WINDOW_MARKERS: &[&str] = &[
    "context_length_exceeded",
    "maximum context length",
    "context window",
    "prompt is too long",
    "too many tokens",
    "input is too long",
    "reduce the length",
    "exceeds the maximum number of tokens",
    "input token count",
];

const CONTENT_POLICY_MARKERS: &[&str] = &["content_policy_violation", "content_filter", "content management policy"];

/// Maps an HTTP status plus the provider's error message/code to an [`ErrorKind`].
pub fn classify(status: u16, message: &str, code: Option<&str>) -> ErrorKind {
    let haystack = format!("{} {}", message.to_lowercase(), code.unwrap_or_default().to_lowercase());
    let has = |markers: &[&str]| markers.iter().any(|m| haystack.contains(m));
    match status {
        400 | 413 if has(CONTEXT_WINDOW_MARKERS) => ErrorKind::ContextWindowExceeded,
        400 if has(CONTENT_POLICY_MARKERS) => ErrorKind::ContentPolicyViolation,
        400 | 413 => ErrorKind::BadRequest,
        401 => ErrorKind::Authentication,
        403 => ErrorKind::PermissionDenied,
        404 => ErrorKind::NotFound,
        408 | 504 => ErrorKind::Timeout,
        422 => ErrorKind::UnprocessableEntity,
        429 => ErrorKind::RateLimit,
        502 | 503 | 529 => ErrorKind::ServiceUnavailable,
        500..=599 => ErrorKind::InternalServer,
        _ => ErrorKind::BadRequest,
    }
}

/// Builds an [`LvError`] from an OpenAI-style error body (`{"error": {"message", "type", "code"}}`),
/// tolerating plain-text bodies.
pub fn from_openai_style(provider: &str, status: u16, retry_after: Option<Duration>, body: &str) -> LvError {
    let parsed: Option<serde_json::Value> = serde_json::from_str(body).ok();
    let err = parsed.as_ref().and_then(|v| v.get("error"));
    let message = err
        .and_then(|e| e.get("message").and_then(|m| m.as_str()).or_else(|| e.as_str()))
        .or_else(|| parsed.as_ref().and_then(|v| v.get("message")).and_then(|m| m.as_str()))
        .map(String::from)
        .unwrap_or_else(|| truncate(body));
    let code = err.and_then(|e| e.get("code").or_else(|| e.get("type"))).and_then(|c| c.as_str());
    LvError::new(classify(status, &message, code), message)
        .with_provider(provider)
        .with_upstream_status(status)
        .with_retry_after(retry_after)
}

pub(crate) fn truncate(body: &str) -> String {
    const MAX: usize = 500;
    if body.len() <= MAX {
        return body.to_string();
    }
    let mut end = MAX;
    while !body.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &body[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classification_table() {
        let cases = [
            (400, "This model's maximum context length is 8192 tokens", None, ErrorKind::ContextWindowExceeded),
            (400, "bad", Some("context_length_exceeded"), ErrorKind::ContextWindowExceeded),
            (400, "prompt is too long: 300000 tokens > 200000 maximum", None, ErrorKind::ContextWindowExceeded),
            (400, "flagged", Some("content_policy_violation"), ErrorKind::ContentPolicyViolation),
            (
                400,
                "The input token count (1200000) exceeds the maximum number of tokens allowed (1048576).",
                Some("INVALID_ARGUMENT"),
                ErrorKind::ContextWindowExceeded,
            ),
            (400, "missing field", None, ErrorKind::BadRequest),
            (401, "bad key", None, ErrorKind::Authentication),
            (403, "nope", None, ErrorKind::PermissionDenied),
            (404, "no model", None, ErrorKind::NotFound),
            (408, "", None, ErrorKind::Timeout),
            (422, "", None, ErrorKind::UnprocessableEntity),
            (429, "slow down", None, ErrorKind::RateLimit),
            (500, "", None, ErrorKind::InternalServer),
            (503, "", None, ErrorKind::ServiceUnavailable),
            (529, "overloaded", None, ErrorKind::ServiceUnavailable),
            (504, "", None, ErrorKind::Timeout),
        ];
        for (status, msg, code, want) in cases {
            assert_eq!(classify(status, msg, code), want, "{status} {msg}");
        }
    }

    #[test]
    fn openai_style_bodies() {
        let e = from_openai_style(
            "openai",
            429,
            Some(Duration::from_secs(3)),
            r#"{"error":{"message":"Rate limit reached","type":"requests","code":"rate_limit_exceeded"}}"#,
        );
        assert_eq!(e.kind, ErrorKind::RateLimit);
        assert_eq!(e.message, "Rate limit reached");
        assert_eq!(e.retry_after, Some(Duration::from_secs(3)));
        assert_eq!(e.upstream_status, Some(429));
        let e = from_openai_style("groq", 502, None, "<html>bad gateway</html>");
        assert_eq!(e.kind, ErrorKind::ServiceUnavailable);
        assert_eq!(e.message, "<html>bad gateway</html>");
        let long = "x".repeat(2000);
        assert!(from_openai_style("p", 500, None, &long).message.len() < 600);
    }
}
