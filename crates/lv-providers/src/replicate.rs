//! Replicate predictions API.
//!
//! Models are addressed as `owner/name` (official models, `POST /v1/models/{owner}/{name}/predictions`)
//! or `owner/name:version` (`POST /v1/predictions` with a version id). Non-streaming calls ask
//! Replicate to wait (`Prefer: wait`) and then poll until the prediction settles; streaming calls
//! create the prediction and read its `urls.stream` SSE feed.

use std::time::Duration;

use lv_http::SseEvent;
use lv_types::{
    Block, Choice, Conversation, ErrorKind, FinishReason, LvError, ModelOutput, OutputDelta, Role, TransformReport,
    Usage,
};
use serde_json::{Map, Value, json};

use crate::{HttpRequest, ProviderAdapter, StreamParser, Target, errors, join_url, resolve_api_key};

const DEFAULT_BASE: &str = "https://api.replicate.com";

#[derive(Debug, Clone, Default)]
pub struct ReplicateAdapter;

fn text_of(blocks: &[Block]) -> String {
    blocks.iter().filter_map(Block::as_text).collect::<Vec<_>>().join("")
}

/// Renders the conversation as Replicate's `prompt` / `system_prompt` inputs.
pub fn render_input(conv: &Conversation, report: &mut TransformReport) -> Map<String, Value> {
    let mut input = Map::new();
    let mut system = text_of(&conv.system);
    let turns: Vec<&lv_types::Turn> = conv
        .turns
        .iter()
        .filter(|t| {
            if t.role == Role::System {
                system.push_str(&text_of(&t.blocks));
                false
            } else {
                true
            }
        })
        .collect();
    let prompt = match turns.as_slice() {
        [only] if only.role == Role::User => text_of(&only.blocks),
        _ => {
            report.emulate("chat_rendered_as_prompt");
            let mut p: String = turns
                .iter()
                .map(|t| {
                    let who = match t.role {
                        Role::Assistant => "Assistant",
                        Role::Tool => "Tool",
                        _ => "User",
                    };
                    format!("{who}: {}\n", text_of(&t.blocks))
                })
                .collect();
            p.push_str("Assistant:");
            p
        }
    };
    if turns.iter().flat_map(|t| &t.blocks).any(|b| !matches!(b, Block::Text { .. })) {
        report.drop("non_text_content");
    }
    input.insert("prompt".into(), prompt.into());
    if !system.is_empty() {
        input.insert("system_prompt".into(), system.into());
    }
    let g = &conv.generation;
    if let Some(m) = g.max_tokens {
        input.insert("max_tokens".into(), m.into());
    }
    for (k, v) in [("temperature", g.temperature), ("top_p", g.top_p)] {
        if let Some(v) = v {
            input.insert(k.into(), v.into());
        }
    }
    if let Some(k) = g.top_k {
        input.insert("top_k".into(), k.into());
    }
    if let Some(s) = g.seed {
        input.insert("seed".into(), s.into());
    }
    if !g.stop.is_empty() {
        input.insert("stop_sequences".into(), g.stop.join(",").into());
    }
    if !conv.tools.is_empty() {
        report.drop("tools");
    }
    if !matches!(conv.output, lv_types::OutputSpec::Text) {
        report.drop("response_format");
    }
    for k in conv.extra_params.keys() {
        report.drop(k.clone());
    }
    if let Some(opts) = conv.provider_options("replicate") {
        input.extend(opts.clone());
    }
    input
}

fn settled_output(body: &Value) -> String {
    match body.get("output") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => parts.iter().filter_map(Value::as_str).collect(),
        _ => String::new(),
    }
}

impl ProviderAdapter for ReplicateAdapter {
    fn id(&self) -> &str {
        "replicate"
    }

    fn build_chat(
        &self,
        conv: &Conversation,
        target: &Target,
        report: &mut TransformReport,
    ) -> Result<HttpRequest, LvError> {
        let key = resolve_api_key(target, Some("REPLICATE_API_TOKEN"))
            .or_else(|| std::env::var("REPLICATE_API_KEY").ok().filter(|k| !k.is_empty()))
            .ok_or_else(|| {
                LvError::new(
                    ErrorKind::Authentication,
                    "no API token for provider `replicate`: set `api_key` or REPLICATE_API_TOKEN",
                )
                .with_provider("replicate")
            })?;
        let base = target.api_base.as_deref().unwrap_or(DEFAULT_BASE);
        let input = render_input(conv, report);
        let (url, mut body) = match target.model.split_once(':') {
            Some((_, version)) => (join_url(base, "v1/predictions"), json!({"version": version, "input": input})),
            None => (join_url(base, &format!("v1/models/{}/predictions", target.model)), json!({"input": input})),
        };
        let mut headers = vec![
            ("content-type".to_string(), "application/json".to_string()),
            ("authorization".to_string(), format!("Bearer {key}")),
        ];
        if conv.stream {
            body["stream"] = true.into();
        } else {
            headers.push(("prefer".into(), "wait=60".into()));
        }
        headers.extend(target.headers.iter().map(|(k, v)| (k.to_lowercase(), v.clone())));
        Ok(HttpRequest { url, headers, body })
    }

    fn poll_url(&self, body: &Value) -> Option<String> {
        matches!(body.get("status").and_then(Value::as_str), Some("starting") | Some("processing"))
            .then(|| body.pointer("/urls/get").and_then(Value::as_str).map(String::from))
            .flatten()
    }

    fn two_step_stream(&self) -> bool {
        true
    }

    fn stream_url(&self, body: &Value) -> Option<String> {
        body.pointer("/urls/stream").and_then(Value::as_str).map(String::from)
    }

    fn parse_chat(&self, body: &Value, target: &Target) -> Result<ModelOutput, LvError> {
        match body.get("status").and_then(Value::as_str) {
            Some("succeeded") => {}
            Some("canceled") => {
                return Err(
                    LvError::new(ErrorKind::InternalServer, "prediction was canceled").with_provider("replicate")
                );
            }
            status => {
                let msg = body.get("error").and_then(Value::as_str).unwrap_or("prediction failed");
                return Err(LvError::new(ErrorKind::InternalServer, format!("{msg} (status {status:?})"))
                    .with_provider("replicate"));
            }
        }
        let metrics = body.get("metrics");
        let usage = metrics.and_then(|m| {
            let i = m.get("input_token_count")?.as_u64()?;
            let o = m.get("output_token_count")?.as_u64()?;
            Some(Usage::new(i, o))
        });
        Ok(ModelOutput {
            id: body["id"].as_str().unwrap_or_default().to_string(),
            model: target.model.clone(),
            created: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0),
            choices: vec![Choice {
                index: 0,
                blocks: vec![Block::text(settled_output(body))],
                finish_reason: Some(FinishReason::Stop),
            }],
            usage,
            ..Default::default()
        })
    }

    fn stream_parser(&self, _target: &Target) -> Box<dyn StreamParser> {
        Box::new(ReplicateStreamParser { started: false })
    }

    fn classify_error(&self, status: u16, retry_after: Option<Duration>, body: &str) -> LvError {
        // Replicate errors are RFC 7807 problem documents: {"title", "detail", "status"}.
        match serde_json::from_str::<Value>(body)
            .ok()
            .and_then(|v| v.get("detail").and_then(Value::as_str).map(String::from))
        {
            Some(detail) => LvError::new(errors::classify(status, &detail, None), detail)
                .with_provider("replicate")
                .with_upstream_status(status)
                .with_retry_after(retry_after),
            None => errors::from_openai_style("replicate", status, retry_after, body),
        }
    }
}

struct ReplicateStreamParser {
    started: bool,
}

impl StreamParser for ReplicateStreamParser {
    fn parse(&mut self, event: &SseEvent) -> Result<Option<Vec<OutputDelta>>, LvError> {
        let mut out = Vec::new();
        if !self.started {
            self.started = true;
            out.push(OutputDelta::Start { id: event.id.clone().unwrap_or_default(), model: String::new(), created: 0 });
        }
        match event.event.as_deref() {
            Some("output") | None => {
                if !event.data.is_empty() {
                    out.push(OutputDelta::Text { choice: 0, text: event.data.clone() });
                }
            }
            Some("done") => {
                let reason = serde_json::from_str::<Value>(&event.data)
                    .ok()
                    .and_then(|v| v.get("reason").and_then(Value::as_str).map(String::from));
                if reason.as_deref() == Some("error") || reason.as_deref() == Some("canceled") {
                    return Err(LvError::new(
                        ErrorKind::InternalServer,
                        format!("prediction ended: {}", reason.unwrap_or_default()),
                    )
                    .with_provider("replicate"));
                }
                out.push(OutputDelta::Finish { choice: 0, reason: FinishReason::Stop });
                return Ok(Some(out));
            }
            Some("error") => {
                return Err(LvError::new(ErrorKind::InternalServer, event.data.clone()).with_provider("replicate"));
            }
            _ => {}
        }
        Ok(Some(out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Secret;
    use lv_types::wire::openai_chat::decode_request;

    fn target(model: &str) -> Target {
        Target {
            provider: "replicate".into(),
            model: model.into(),
            api_key: Some(Secret::new("r8_x")),
            ..Default::default()
        }
    }

    #[test]
    fn official_and_versioned_models() {
        let conv = decode_request(json!({"model": "x", "max_tokens": 9, "stop": ["A", "B"], "messages": [{"role": "system", "content": "sys"}, {"role": "user", "content": "hi"}]})).unwrap();
        let mut report = TransformReport::default();
        let r = ReplicateAdapter.build_chat(&conv, &target("meta/llama-3-8b-instruct"), &mut report).unwrap();
        assert_eq!(r.url, "https://api.replicate.com/v1/models/meta/llama-3-8b-instruct/predictions");
        assert_eq!(
            r.body["input"],
            json!({"prompt": "hi", "system_prompt": "sys", "max_tokens": 9, "stop_sequences": "A,B"})
        );
        assert!(r.headers.contains(&("prefer".into(), "wait=60".into())));
        assert!(report.is_empty());
        let r = ReplicateAdapter.build_chat(&conv, &target("owner/model:abc123"), &mut report).unwrap();
        assert_eq!(r.url, "https://api.replicate.com/v1/predictions");
        assert_eq!(r.body["version"], "abc123");
    }

    #[test]
    fn multi_turn_is_rendered_and_reported() {
        let conv = decode_request(json!({"model": "x", "messages": [
            {"role": "user", "content": "a"}, {"role": "assistant", "content": "b"}, {"role": "user", "content": "c"}]})).unwrap();
        let mut report = TransformReport::default();
        let input = render_input(&conv, &mut report);
        assert_eq!(input["prompt"], "User: a\nAssistant: b\nUser: c\nAssistant:");
        assert_eq!(report.emulated, vec!["chat_rendered_as_prompt"]);
    }

    #[test]
    fn polling_and_parsing() {
        assert_eq!(
            ReplicateAdapter.poll_url(&json!({"status": "processing", "urls": {"get": "u"}})).as_deref(),
            Some("u")
        );
        assert!(ReplicateAdapter.poll_url(&json!({"status": "succeeded"})).is_none());
        let out = ReplicateAdapter
            .parse_chat(&json!({"id": "p1", "status": "succeeded", "output": ["He", "llo"], "metrics": {"input_token_count": 3, "output_token_count": 2}}), &target("m/n"))
            .unwrap();
        assert_eq!(out.text(), "Hello");
        assert_eq!(out.usage.unwrap().total_tokens, 5);
        let err =
            ReplicateAdapter.parse_chat(&json!({"status": "failed", "error": "CUDA OOM"}), &target("m/n")).unwrap_err();
        assert!(err.message.contains("CUDA OOM"));
        let e = ReplicateAdapter.classify_error(
            422,
            None,
            r#"{"title":"Invalid input","detail":"prompt is required","status":422}"#,
        );
        assert_eq!((e.kind, e.message.as_str()), (ErrorKind::UnprocessableEntity, "prompt is required"));
    }

    #[test]
    fn stream_events() {
        let mut p = ReplicateStreamParser { started: false };
        let ev = |e: &str, d: &str| SseEvent { event: Some(e.into()), data: d.into(), id: Some("1".into()) };
        let d = p.parse(&ev("output", "Hel")).unwrap().unwrap();
        assert_eq!(d[1], OutputDelta::Text { choice: 0, text: "Hel".into() });
        let d = p.parse(&ev("done", "{}")).unwrap().unwrap();
        assert_eq!(d[0], OutputDelta::Finish { choice: 0, reason: FinishReason::Stop });
        assert!(p.parse(&ev("error", "boom")).is_err());
        assert!(p.parse(&ev("done", r#"{"reason":"canceled"}"#)).is_err());
    }
}
