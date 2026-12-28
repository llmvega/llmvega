//! Answers made up for testing: `mock_response` answers without calling a provider, or fails
//! as a provider would; `mock_testing_fallbacks` and `mock_timeout` fail the model asked for, so its
//! fallbacks are tried. A made-up failure never counts against a deployment.

use lv_providers::exec::{ChatResult, ChatStream, estimate_tokens};
use lv_types::{
    Block, Choice, Conversation, ErrorKind, FinishReason, LvError, ModelOutput, OutputDelta, TransformReport, Usage,
};
use serde_json::{Map, Value};

#[derive(Debug, Default)]
pub(crate) struct Mock {
    /// The text to answer with.
    pub(crate) answer: Option<String>,
    /// How the model asked for is to fail, before any deployment of it is tried.
    pub(crate) failure: Option<LvError>,
}

/// Takes the testing parameters out of a request's own.
pub(crate) fn take(params: &mut Map<String, Value>) -> Result<Mock, LvError> {
    let bad = |m: &str| LvError::bad_request(m.to_string());
    let flag = |params: &mut Map<String, Value>, name: &str| -> Result<bool, LvError> {
        match params.remove(name) {
            None | Some(Value::Null) => Ok(false),
            Some(Value::Bool(b)) => Ok(b),
            Some(_) => Err(bad(&format!("`{name}` is true or false"))),
        }
    };
    let mut mock = Mock::default();
    match params.remove("mock_response") {
        None | Some(Value::Null) => {}
        Some(Value::String(text)) => mock.answer = Some(text),
        Some(Value::Object(o)) => {
            let e = o.get("error").and_then(Value::as_object).ok_or_else(|| {
                bad("`mock_response` is the text to answer with, or {\"error\": {\"code\": ..., \"message\": ...}}")
            })?;
            let code = e.get("code").and_then(Value::as_str).unwrap_or("internal_server_error");
            let kind = ErrorKind::from_code(code)
                .ok_or_else(|| bad(&format!("`mock_response.error.code`: unknown error code `{code}`")))?;
            let message = e.get("message").and_then(Value::as_str).unwrap_or("mock_response: a made-up failure");
            mock.failure = Some(LvError::new(kind, message));
        }
        Some(_) => return Err(bad("`mock_response` is a string or an object")),
    }
    if flag(params, "mock_testing_fallbacks")? && mock.failure.is_none() {
        mock.failure = Some(LvError::new(
            ErrorKind::ServiceUnavailable,
            "mock_testing_fallbacks: the model asked for was skipped, as if it had failed",
        ));
    }
    if flag(params, "mock_timeout")? && mock.failure.is_none() {
        mock.failure = Some(LvError::new(ErrorKind::Timeout, "mock_timeout: the model asked for timed out"));
    }
    Ok(mock)
}

fn usage(conv: &Conversation, text: &str) -> Usage {
    Usage { estimated: true, ..Usage::new(estimate_tokens(&conv.text_for_estimation()), estimate_tokens(text)) }
}

fn id() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("chatcmpl-mock-{:x}-{n}", now() as u64)
}

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// The answer, as from `model`.
pub(crate) fn answer(conv: &Conversation, model: &str, text: &str) -> ChatResult {
    let output = ModelOutput {
        id: id(),
        model: model.to_string(),
        created: now(),
        choices: vec![Choice {
            index: 0,
            blocks: vec![Block::Text { text: text.to_string(), cache_control: None }],
            finish_reason: Some(FinishReason::Stop),
        }],
        usage: Some(usage(conv, text)),
        system_fingerprint: None,
        provider_fields: Map::new(),
    };
    ChatResult { output, report: TransformReport::default() }
}

/// The answer as a stream: the text in one delta.
pub(crate) fn answer_stream(conv: &Conversation, model: &str, text: &str) -> ChatStream {
    let deltas = vec![
        Ok(OutputDelta::Start { id: id(), model: model.to_string(), created: now() }),
        Ok(OutputDelta::Text { choice: 0, text: text.to_string() }),
        Ok(OutputDelta::Finish { choice: 0, reason: FinishReason::Stop }),
        Ok(OutputDelta::Usage { usage: usage(conv, text) }),
    ];
    ChatStream { stream: Box::pin(futures::stream::iter(deltas)), report: TransformReport::default() }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn take_from(v: Value) -> Result<Mock, LvError> {
        take(&mut v.as_object().unwrap().clone())
    }

    #[test]
    fn testing_parameters_are_read_and_checked() {
        assert_eq!(take_from(json!({"mock_response": "hi"})).unwrap().answer.as_deref(), Some("hi"));
        let e = take_from(json!({"mock_response": {"error": {"code": "rate_limited"}}})).unwrap().failure.unwrap();
        assert_eq!(e.kind, ErrorKind::RateLimit);
        assert_eq!(take_from(json!({"mock_timeout": true})).unwrap().failure.unwrap().kind, ErrorKind::Timeout);
        let f = take_from(json!({"mock_testing_fallbacks": true})).unwrap().failure.unwrap();
        assert_eq!(f.kind, ErrorKind::ServiceUnavailable);
        assert!(take_from(json!({"mock_response": 3})).is_err());
        assert!(take_from(json!({"mock_response": {"error": {"code": "nope"}}})).is_err());
        assert!(take_from(json!({"mock_timeout": "yes"})).is_err());
        let none = take_from(json!({})).unwrap();
        assert!(none.answer.is_none() && none.failure.is_none());
    }
}
