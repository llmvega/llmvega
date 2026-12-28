//! Ollama native API (`/api/chat` with NDJSON streaming, `/api/embed`).

use std::time::Duration;

use lv_http::SseEvent;
use lv_types::{
    Block, Choice, Conversation, EmbeddingInput, EmbeddingOutput, EmbeddingRequest, EmbeddingVector, ErrorKind,
    FinishReason, LvError, MediaSource, ModelOutput, OutputDelta, OutputSpec, Role, TransformReport, Usage,
};
use serde_json::{Map, Value, json};

use crate::{HttpRequest, ProviderAdapter, StreamFormat, StreamParser, Target, errors, join_url};

const DEFAULT_BASE: &str = "http://localhost:11434";

#[derive(Debug, Clone, Default)]
pub struct OllamaAdapter;

impl OllamaAdapter {
    fn url(&self, target: &Target, path: &str) -> String {
        join_url(target.api_base.as_deref().unwrap_or(DEFAULT_BASE), path)
    }

    fn headers(&self, target: &Target) -> Vec<(String, String)> {
        let mut h = vec![("content-type".to_string(), "application/json".to_string())];
        if let Some(k) = &target.api_key {
            h.push(("authorization".into(), format!("Bearer {}", k.expose())));
        }
        h.extend(target.headers.iter().map(|(k, v)| (k.to_lowercase(), v.clone())));
        h
    }
}

fn text_of(blocks: &[Block]) -> String {
    blocks.iter().filter_map(Block::as_text).collect::<Vec<_>>().join("")
}

pub fn encode_request(conv: &Conversation, model: &str, report: &mut TransformReport) -> Value {
    let tool_names: std::collections::HashMap<&str, &str> = conv
        .turns
        .iter()
        .flat_map(|t| &t.blocks)
        .filter_map(|b| match b {
            Block::ToolCall { id, name, .. } => Some((id.as_str(), name.as_str())),
            _ => None,
        })
        .collect();
    let mut messages = Vec::new();
    if !conv.system.is_empty() {
        messages.push(json!({"role": "system", "content": text_of(&conv.system)}));
    }
    for turn in &conv.turns {
        match turn.role {
            Role::Tool => {
                for b in &turn.blocks {
                    if let Block::ToolResult { tool_call_id, content, .. } = b {
                        let mut m = json!({"role": "tool", "content": text_of(content)});
                        if let Some(name) = tool_names.get(tool_call_id.as_str()) {
                            m["tool_name"] = (*name).into();
                        }
                        messages.push(m);
                    }
                }
            }
            role => {
                let role = match role {
                    Role::System => "system",
                    Role::User => "user",
                    _ => "assistant",
                };
                let mut m = json!({"role": role, "content": text_of(&turn.blocks)});
                let mut images = Vec::new();
                let mut calls = Vec::new();
                for b in &turn.blocks {
                    match b {
                        Block::Image { source: MediaSource::Base64 { data, .. }, .. } => images.push(data.clone()),
                        Block::Image { .. } => report.drop("image.url"),
                        Block::ToolCall { name, arguments, .. } => {
                            let args: Value = serde_json::from_str(arguments).unwrap_or_else(|_| json!({}));
                            calls.push(json!({"function": {"name": name, "arguments": args}}));
                        }
                        Block::Thinking { text, .. } => m["thinking"] = text.clone().into(),
                        Block::Audio { .. } | Block::Document { .. } => report.drop("non_image_media"),
                        _ => {}
                    }
                }
                if !images.is_empty() {
                    m["images"] = json!(images);
                }
                if !calls.is_empty() {
                    m["tool_calls"] = Value::Array(calls);
                }
                messages.push(m);
            }
        }
    }
    let mut body = Map::new();
    body.insert("model".into(), model.into());
    body.insert("messages".into(), Value::Array(messages));
    // Ollama streams by default; always state it explicitly.
    body.insert("stream".into(), conv.stream.into());
    let g = &conv.generation;
    let mut options = Map::new();
    let mut put = |k: &str, v: Option<Value>| {
        if let Some(v) = v {
            options.insert(k.into(), v);
        }
    };
    put("num_predict", g.max_tokens.map(Into::into));
    put("temperature", g.temperature.map(Into::into));
    put("top_p", g.top_p.map(Into::into));
    put("top_k", g.top_k.map(Into::into));
    put("seed", g.seed.map(Into::into));
    put("presence_penalty", g.presence_penalty.map(Into::into));
    put("frequency_penalty", g.frequency_penalty.map(Into::into));
    if !g.stop.is_empty() {
        options.insert("stop".into(), json!(g.stop));
    }
    if !options.is_empty() {
        body.insert("options".into(), Value::Object(options));
    }
    match &conv.output {
        OutputSpec::Text => {}
        OutputSpec::JsonObject => {
            body.insert("format".into(), "json".into());
        }
        OutputSpec::JsonSchema { schema, .. } => {
            body.insert("format".into(), schema.clone());
        }
    }
    if let Some(r) = &conv.reasoning {
        body.insert("think".into(), (r.effort.as_deref() != Some("none")).into());
    }
    if !conv.tools.is_empty() {
        let tools: Vec<Value> = conv
            .tools
            .iter()
            .map(|t| json!({"type": "function", "function": {"name": t.name, "description": t.description.clone().unwrap_or_default(), "parameters": t.parameters}}))
            .collect();
        body.insert("tools".into(), Value::Array(tools));
    }
    if conv.tool_choice.is_some() {
        report.drop("tool_choice");
    }
    for k in conv.extra_params.keys() {
        report.drop(k.clone());
    }
    if let Some(opts) = conv.provider_options("ollama") {
        for (k, v) in opts {
            body.insert(k.clone(), v.clone());
        }
    }
    Value::Object(body)
}

fn finish(done_reason: Option<&str>, tool_calls: bool) -> FinishReason {
    match done_reason {
        _ if tool_calls => FinishReason::ToolCalls,
        Some("length") => FinishReason::Length,
        Some("stop") | None => FinishReason::Stop,
        Some(other) => FinishReason::Other(other.to_string()),
    }
}

fn usage(v: &Value) -> Option<Usage> {
    let p = v.get("prompt_eval_count").and_then(Value::as_u64);
    let c = v.get("eval_count").and_then(Value::as_u64);
    (p.is_some() || c.is_some()).then(|| Usage::new(p.unwrap_or(0), c.unwrap_or(0)))
}

fn tool_call_blocks(msg: &Value, counter: &mut u32) -> Vec<Block> {
    msg.get("tool_calls")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|tc| {
            *counter += 1;
            Block::ToolCall {
                id: format!("call_ollama_{counter}"),
                name: tc["function"]["name"].as_str().unwrap_or_default().to_string(),
                arguments: tc["function"].get("arguments").map(Value::to_string).unwrap_or_else(|| "{}".into()),
            }
        })
        .collect()
}

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

impl ProviderAdapter for OllamaAdapter {
    fn default_address_is_public(&self) -> bool {
        false
    }

    fn requires_credentials(&self) -> bool {
        false
    }

    fn id(&self) -> &str {
        "ollama"
    }

    fn stream_format(&self, _target: &Target) -> StreamFormat {
        StreamFormat::NdJson
    }

    fn build_chat(
        &self,
        conv: &Conversation,
        target: &Target,
        report: &mut TransformReport,
    ) -> Result<HttpRequest, LvError> {
        Ok(HttpRequest {
            url: self.url(target, "api/chat"),
            headers: self.headers(target),
            body: encode_request(conv, &target.model, report),
        })
    }

    fn parse_chat(&self, body: &Value, target: &Target) -> Result<ModelOutput, LvError> {
        let msg = body
            .get("message")
            .ok_or_else(|| LvError::internal("ollama response has no `message`").with_provider("ollama"))?;
        let mut blocks = Vec::new();
        if let Some(t) = msg.get("thinking").and_then(Value::as_str).filter(|t| !t.is_empty()) {
            blocks.push(Block::Thinking { text: t.to_string(), signature: None, redacted: false });
        }
        if let Some(t) = msg.get("content").and_then(Value::as_str).filter(|t| !t.is_empty()) {
            blocks.push(Block::text(t));
        }
        let calls = tool_call_blocks(msg, &mut 0);
        let has_calls = !calls.is_empty();
        blocks.extend(calls);
        Ok(ModelOutput {
            id: format!("ollama-{}", now()),
            model: body.get("model").and_then(Value::as_str).unwrap_or(&target.model).to_string(),
            created: now(),
            choices: vec![Choice {
                index: 0,
                blocks,
                finish_reason: Some(finish(body.get("done_reason").and_then(Value::as_str), has_calls)),
            }],
            usage: usage(body),
            ..Default::default()
        })
    }

    fn stream_parser(&self, _target: &Target) -> Box<dyn StreamParser> {
        Box::new(OllamaStreamParser::default())
    }

    fn classify_error(&self, status: u16, retry_after: Option<Duration>, body: &str) -> LvError {
        errors::from_openai_style("ollama", status, retry_after, body)
    }

    fn build_embedding(&self, req: &EmbeddingRequest, target: &Target) -> Result<HttpRequest, LvError> {
        let input: Vec<String> = req
            .inputs
            .iter()
            .map(|i| match i {
                EmbeddingInput::Text(t) => Ok(t.clone()),
                EmbeddingInput::Tokens(_) => {
                    Err(LvError::bad_request("ollama embeddings accept text input only").with_param("input"))
                }
            })
            .collect::<Result<_, _>>()?;
        let mut body = json!({"model": target.model, "input": input});
        if let Some(d) = req.dimensions {
            body["dimensions"] = d.into();
        }
        Ok(HttpRequest { url: self.url(target, "api/embed"), headers: self.headers(target), body })
    }

    fn parse_embedding(&self, body: &Value, target: &Target) -> Result<EmbeddingOutput, LvError> {
        let embs = body.get("embeddings").and_then(Value::as_array).ok_or_else(|| {
            LvError::new(ErrorKind::ApiConnection, "ollama embed response has no `embeddings`").with_provider("ollama")
        })?;
        Ok(EmbeddingOutput {
            model: target.model.clone(),
            data: embs
                .iter()
                .map(|e| {
                    EmbeddingVector::Float(
                        e.as_array()
                            .map(|a| a.iter().filter_map(Value::as_f64).map(|f| f as f32).collect())
                            .unwrap_or_default(),
                    )
                })
                .collect(),
            usage: Usage::new(body.get("prompt_eval_count").and_then(Value::as_u64).unwrap_or(0), 0),
        })
    }
}

#[derive(Default)]
struct OllamaStreamParser {
    started: bool,
    calls: u32,
    saw_calls: bool,
}

impl StreamParser for OllamaStreamParser {
    fn parse(&mut self, event: &SseEvent) -> Result<Option<Vec<OutputDelta>>, LvError> {
        let line: Value = serde_json::from_str(&event.data).map_err(|e| {
            LvError::new(ErrorKind::ApiConnection, format!("malformed stream line: {e}")).with_provider("ollama")
        })?;
        if let Some(err) = line.get("error").and_then(Value::as_str) {
            return Err(LvError::new(ErrorKind::InternalServer, err).with_provider("ollama"));
        }
        let mut out = Vec::new();
        if !self.started {
            self.started = true;
            out.push(OutputDelta::Start {
                id: format!("ollama-{}", now()),
                model: line["model"].as_str().unwrap_or_default().to_string(),
                created: now(),
            });
        }
        let msg = &line["message"];
        if let Some(t) = msg.get("thinking").and_then(Value::as_str).filter(|t| !t.is_empty()) {
            out.push(OutputDelta::Thinking { choice: 0, text: t.to_string() });
        }
        if let Some(t) = msg.get("content").and_then(Value::as_str).filter(|t| !t.is_empty()) {
            out.push(OutputDelta::Text { choice: 0, text: t.to_string() });
        }
        for b in tool_call_blocks(msg, &mut self.calls) {
            if let Block::ToolCall { id, name, arguments } = b {
                self.saw_calls = true;
                let index = self.calls - 1;
                out.push(OutputDelta::ToolCallStart { choice: 0, index, id, name });
                out.push(OutputDelta::ToolCallArguments { choice: 0, index, fragment: arguments });
            }
        }
        if line.get("done").and_then(Value::as_bool) == Some(true) {
            out.push(OutputDelta::Finish {
                choice: 0,
                reason: finish(line.get("done_reason").and_then(Value::as_str), self.saw_calls),
            });
            if let Some(u) = usage(&line) {
                out.push(OutputDelta::Usage { usage: u });
            }
        }
        Ok(Some(out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lv_types::wire::openai_chat::decode_request;

    #[test]
    fn encodes_native_request() {
        let conv = decode_request(json!({
            "model": "x",
            "messages": [
                {"role": "system", "content": "sys"},
                {"role": "user", "content": [{"type": "text", "text": "what"}, {"type": "image_url", "image_url": {"url": "data:image/png;base64,QQ=="}}]},
                {"role": "assistant", "content": null, "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "f", "arguments": "{\"a\":1}"}}]},
                {"role": "tool", "tool_call_id": "c1", "content": "res"}
            ],
            "max_tokens": 7, "temperature": 0.1, "response_format": {"type": "json_object"}
        }))
        .unwrap();
        let body = encode_request(&conv, "llama3.2", &mut TransformReport::default());
        assert_eq!(body["stream"], false);
        assert_eq!(body["messages"][1]["images"], json!(["QQ=="]));
        assert_eq!(body["messages"][2]["tool_calls"][0]["function"]["arguments"], json!({"a": 1}));
        assert_eq!(body["messages"][3], json!({"role": "tool", "content": "res", "tool_name": "f"}));
        assert_eq!(body["options"], json!({"num_predict": 7, "temperature": 0.1}));
        assert_eq!(body["format"], "json");
    }

    #[test]
    fn parses_response_and_stream_lines() {
        let out = OllamaAdapter
            .parse_chat(
                &json!({"model": "llama3.2", "message": {"role": "assistant", "content": "",
                    "tool_calls": [{"function": {"name": "f", "arguments": {"a": 1}}}]},
                    "done": true, "done_reason": "stop", "prompt_eval_count": 8, "eval_count": 3}),
                &Target::default(),
            )
            .unwrap();
        assert_eq!(out.choices[0].finish_reason, Some(FinishReason::ToolCalls));
        assert_eq!(out.usage.unwrap().total_tokens, 11);

        let mut p = OllamaStreamParser::default();
        let ev = |v: Value| SseEvent { data: v.to_string(), ..Default::default() };
        let mut d = p
            .parse(&ev(json!({"model": "m", "message": {"role": "assistant", "content": "He"}, "done": false})))
            .unwrap()
            .unwrap();
        d.extend(p.parse(&ev(json!({"model": "m", "message": {"content": ""}, "done": true, "done_reason": "length", "prompt_eval_count": 2, "eval_count": 1}))).unwrap().unwrap());
        assert_eq!(d[1], OutputDelta::Text { choice: 0, text: "He".into() });
        assert_eq!(d[2], OutputDelta::Finish { choice: 0, reason: FinishReason::Length });
        assert!(matches!(d[3], OutputDelta::Usage { usage } if usage.total_tokens == 3));
        assert!(p.parse(&ev(json!({"error": "model not found"}))).is_err());
    }
}
