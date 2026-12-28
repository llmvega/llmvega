//! Anthropic Messages API as an *ingress* format (`POST /v1/messages`), so Anthropic SDK clients
//! can call any model behind the gateway. (Anthropic as an upstream provider lives in
//! `lv-providers`.)

use serde_json::{Value, json};

use crate::{
    Block, CacheControl, Conversation, FinishReason, GenerationParams, LvError, MediaSource, ModelOutput, OutputDelta,
    ReasoningSpec, Role, ToolChoice, ToolDef, Turn, Usage,
};

const KNOWN_KEYS: &[&str] = &[
    "model",
    "messages",
    "system",
    "max_tokens",
    "temperature",
    "top_p",
    "top_k",
    "stop_sequences",
    "stream",
    "tools",
    "tool_choice",
    "thinking",
    "metadata",
    "provider_options",
];

fn cache_control(v: &Value) -> Option<CacheControl> {
    v.get("cache_control").and_then(|c| serde_json::from_value(c.clone()).ok())
}

fn decode_source(src: &Value) -> Result<MediaSource, LvError> {
    match src.get("type").and_then(Value::as_str) {
        Some("base64") => Ok(MediaSource::Base64 {
            media_type: src["media_type"].as_str().unwrap_or_default().to_string(),
            data: src["data"].as_str().unwrap_or_default().to_string(),
        }),
        Some("url") => Ok(MediaSource::Url { url: src["url"].as_str().unwrap_or_default().to_string() }),
        Some("file") => Ok(MediaSource::FileId { file_id: src["file_id"].as_str().unwrap_or_default().to_string() }),
        Some("text") => Ok(MediaSource::Base64 {
            media_type: "text/plain".into(),
            data: encode_b64(src["data"].as_str().unwrap_or_default().as_bytes()),
        }),
        other => Err(LvError::bad_request(format!("unsupported content source type {other:?}"))),
    }
}

/// Minimal standard base64 encoder (used for inline text documents only).
fn encode_b64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { T[n as usize & 63] as char } else { '=' });
    }
    out
}

fn decode_block(b: &Value) -> Result<Block, LvError> {
    Ok(match b.get("type").and_then(Value::as_str) {
        Some("text") => {
            Block::Text { text: b["text"].as_str().unwrap_or_default().to_string(), cache_control: cache_control(b) }
        }
        Some("image") => Block::Image { source: decode_source(&b["source"])?, detail: None },
        Some("document") => Block::Document {
            source: decode_source(&b["source"])?,
            filename: b.get("title").and_then(Value::as_str).map(String::from),
        },
        Some("thinking") => Block::Thinking {
            text: b["thinking"].as_str().unwrap_or_default().to_string(),
            signature: b.get("signature").and_then(Value::as_str).map(String::from),
            redacted: false,
        },
        Some("redacted_thinking") => Block::Thinking {
            text: b["data"].as_str().unwrap_or_default().to_string(),
            signature: None,
            redacted: true,
        },
        Some("tool_use") => Block::ToolCall {
            id: b["id"].as_str().unwrap_or_default().to_string(),
            name: b["name"].as_str().unwrap_or_default().to_string(),
            arguments: b.get("input").map(Value::to_string).unwrap_or_else(|| "{}".into()),
        },
        Some("tool_result") => Block::ToolResult {
            tool_call_id: b["tool_use_id"].as_str().unwrap_or_default().to_string(),
            content: decode_content(b.get("content"))?,
            is_error: b.get("is_error").and_then(Value::as_bool).unwrap_or(false),
        },
        _ => Block::Opaque { provider: "anthropic".into(), raw: b.clone() },
    })
}

fn decode_content(c: Option<&Value>) -> Result<Vec<Block>, LvError> {
    match c {
        None | Some(Value::Null) => Ok(vec![]),
        Some(Value::String(s)) => Ok(vec![Block::text(s.clone())]),
        Some(Value::Array(items)) => items.iter().map(decode_block).collect(),
        Some(_) => Err(LvError::bad_request("content must be a string or an array of blocks")),
    }
}

pub fn decode_request(body: Value) -> Result<Conversation, LvError> {
    let Value::Object(mut obj) = body else {
        return Err(LvError::bad_request("request body must be a JSON object"));
    };
    let model = match obj.get("model") {
        Some(Value::String(m)) if !m.is_empty() => m.clone(),
        _ => return Err(LvError::bad_request("model: Field required").with_param("model")),
    };
    let max_tokens = obj
        .get("max_tokens")
        .and_then(Value::as_u64)
        .ok_or_else(|| LvError::bad_request("max_tokens: Field required").with_param("max_tokens"))?;
    let messages = match obj.get("messages") {
        Some(Value::Array(m)) if !m.is_empty() => m.clone(),
        _ => return Err(LvError::bad_request("messages: must be a non-empty array").with_param("messages")),
    };
    let mut conv = Conversation { model, ..Default::default() };
    conv.system = decode_content(obj.get("system"))?;
    for (i, m) in messages.iter().enumerate() {
        let at = |e: LvError| e.with_param(format!("messages.{i}"));
        let blocks = decode_content(m.get("content")).map_err(at)?;
        match m.get("role").and_then(Value::as_str) {
            Some("assistant") => conv.turns.push(Turn::new(Role::Assistant, blocks)),
            Some("user") => {
                // Tool results become a tool turn, preceding any other user content.
                let (results, rest): (Vec<Block>, Vec<Block>) =
                    blocks.into_iter().partition(|b| matches!(b, Block::ToolResult { .. }));
                if !results.is_empty() {
                    conv.turns.push(Turn::new(Role::Tool, results));
                }
                if !rest.is_empty() {
                    conv.turns.push(Turn::new(Role::User, rest));
                }
            }
            other => return Err(at(LvError::bad_request(format!("unsupported role {other:?}")))),
        }
    }
    conv.generation = GenerationParams {
        max_tokens: Some(max_tokens as u32),
        temperature: obj.get("temperature").and_then(Value::as_f64),
        top_p: obj.get("top_p").and_then(Value::as_f64),
        top_k: obj.get("top_k").and_then(Value::as_u64).map(|k| k as u32),
        stop: obj
            .get("stop_sequences")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|s| s.as_str().map(String::from)).collect())
            .unwrap_or_default(),
        ..Default::default()
    };
    conv.stream = obj.get("stream").and_then(Value::as_bool).unwrap_or(false);
    conv.stream_include_usage = true;
    conv.user = obj.get("metadata").and_then(|m| m.get("user_id")).and_then(Value::as_str).map(String::from);
    if let Some(tools) = obj.get("tools").and_then(Value::as_array) {
        for t in tools {
            match t.get("type").and_then(Value::as_str) {
                None | Some("custom") => conv.tools.push(ToolDef {
                    name: t["name"].as_str().unwrap_or_default().to_string(),
                    description: t.get("description").and_then(Value::as_str).map(String::from),
                    parameters: t.get("input_schema").cloned().unwrap_or_else(|| json!({"type": "object"})),
                    strict: None,
                }),
                Some(_) => {
                    // Server tools (web search, code execution, …) only work when the upstream is
                    // Anthropic; carry them as provider options for that case.
                    let opts = conv.provider_options.entry("anthropic".into()).or_default();
                    let list = opts.entry("server_tools").or_insert_with(|| Value::Array(vec![]));
                    if let Value::Array(a) = list {
                        a.push(t.clone());
                    }
                }
            }
        }
    }
    if let Some(tc) = obj.get("tool_choice") {
        conv.tool_choice = Some(match tc.get("type").and_then(Value::as_str) {
            Some("auto") => ToolChoice::Auto,
            Some("any") => ToolChoice::Required,
            Some("none") => ToolChoice::None,
            Some("tool") => ToolChoice::Tool(tc["name"].as_str().unwrap_or_default().to_string()),
            other => {
                return Err(
                    LvError::bad_request(format!("invalid tool_choice type {other:?}")).with_param("tool_choice")
                );
            }
        });
        if tc.get("disable_parallel_tool_use").and_then(Value::as_bool) == Some(true) {
            conv.parallel_tool_calls = Some(false);
        }
    }
    if let Some(t) = obj.get("thinking") {
        match t.get("type").and_then(Value::as_str) {
            Some("enabled") => {
                conv.reasoning = Some(ReasoningSpec {
                    effort: None,
                    budget_tokens: t.get("budget_tokens").and_then(Value::as_u64).map(|b| b as u32),
                })
            }
            Some("disabled") => {
                conv.reasoning = Some(ReasoningSpec { effort: Some("none".into()), budget_tokens: None })
            }
            _ => {}
        }
    }
    if let Some(po) = obj.get("provider_options").and_then(Value::as_object) {
        for (k, v) in po {
            if let Some(o) = v.as_object() {
                conv.provider_options.entry(k.clone()).or_default().extend(o.clone());
            }
        }
    }
    obj.retain(|k, _| !KNOWN_KEYS.contains(&k.as_str()));
    conv.extra_params = obj;
    Ok(conv)
}

pub fn stop_reason(r: &FinishReason) -> &str {
    match r {
        FinishReason::Stop => "end_turn",
        FinishReason::Length => "max_tokens",
        FinishReason::ToolCalls => "tool_use",
        FinishReason::ContentFilter => "refusal",
        FinishReason::Other(s) => s,
    }
}

/// Anthropic reports uncached input separately from cache reads/writes.
pub fn encode_usage(u: &Usage) -> Value {
    json!({
        "input_tokens": u.prompt_tokens.saturating_sub(u.cache_read_tokens + u.cache_write_tokens),
        "output_tokens": u.completion_tokens,
        "cache_read_input_tokens": u.cache_read_tokens,
        "cache_creation_input_tokens": u.cache_write_tokens,
    })
}

fn encode_block(b: &Block) -> Option<Value> {
    Some(match b {
        Block::Text { text, .. } | Block::Refusal { text } => json!({"type": "text", "text": text}),
        Block::Thinking { text, redacted: true, .. } => json!({"type": "redacted_thinking", "data": text}),
        Block::Thinking { text, signature, .. } => {
            json!({"type": "thinking", "thinking": text, "signature": signature.clone().unwrap_or_default()})
        }
        Block::ToolCall { id, name, arguments } => {
            json!({"type": "tool_use", "id": id, "name": name, "input": serde_json::from_str::<Value>(arguments).unwrap_or_else(|_| json!({}))})
        }
        Block::Opaque { provider, raw } if provider == "anthropic" => raw.clone(),
        _ => return None,
    })
}

pub fn encode_response(out: &ModelOutput) -> Value {
    let choice = out.choices.first();
    let content: Vec<Value> = choice.map(|c| c.blocks.iter().filter_map(encode_block).collect()).unwrap_or_default();
    let id = if out.id.starts_with("msg_") { out.id.clone() } else { format!("msg_{}", out.id) };
    json!({
        "id": id,
        "type": "message",
        "role": "assistant",
        "model": out.model,
        "content": content,
        "stop_reason": choice.and_then(|c| c.finish_reason.as_ref()).map(stop_reason),
        "stop_sequence": Value::Null,
        "usage": encode_usage(&out.usage.unwrap_or_default()),
    })
}

/// Starts an SSE comment line that carries an error event's stable code (`rate_limited`, …) in a
/// stream: the Anthropic format has no field for it, and SSE readers skip comment lines.
pub const ERROR_CODE_COMMENT: &str = ": error-code ";

/// An error event of a stream, with its stable code in a comment line before it.
pub fn encode_stream_error(e: &LvError) -> String {
    format!("{ERROR_CODE_COMMENT}{}\nevent: error\ndata: {}\n\n", e.kind.code(), encode_error(e))
}

/// Anthropic error body: `{"type": "error", "error": {"type", "message"}}`.
pub fn encode_error(e: &LvError) -> Value {
    use crate::ErrorKind::*;
    let t = match e.kind {
        Authentication => "authentication_error",
        PermissionDenied => "permission_error",
        NotFound => "not_found_error",
        RateLimit | BudgetExceeded | BudgetExceededPayment => "rate_limit_error",
        ServiceUnavailable | NoDeploymentsAvailable => "overloaded_error",
        InternalServer | ApiConnection | Timeout => "api_error",
        _ => "invalid_request_error",
    };
    json!({"type": "error", "error": {"type": t, "message": e.message}})
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Open {
    Text,
    Thinking,
    Tool(u32),
}

/// Turns IR deltas into Anthropic SSE events (`(event name, data)` pairs).
#[derive(Debug, Default)]
pub struct EventEncoder {
    model: String,
    index: u32,
    open: Option<Open>,
    started: bool,
    stop: Option<String>,
    usage: Option<Usage>,
}

impl EventEncoder {
    pub fn with_model(model: impl Into<String>) -> Self {
        Self { model: model.into(), ..Default::default() }
    }

    fn close(&mut self, out: &mut Vec<(String, Value)>) {
        if self.open.take().is_some() {
            out.push(("content_block_stop".into(), json!({"type": "content_block_stop", "index": self.index})));
            self.index += 1;
        }
    }

    fn ensure(&mut self, want: Open, start: Value, out: &mut Vec<(String, Value)>) {
        if self.open != Some(want) {
            self.close(out);
            out.push((
                "content_block_start".into(),
                json!({"type": "content_block_start", "index": self.index, "content_block": start}),
            ));
            self.open = Some(want);
        }
    }

    fn delta(&self, d: Value) -> (String, Value) {
        ("content_block_delta".into(), json!({"type": "content_block_delta", "index": self.index, "delta": d}))
    }

    pub fn encode(&mut self, delta: &OutputDelta) -> Vec<(String, Value)> {
        let mut out = Vec::new();
        match delta {
            OutputDelta::Start { id, model, .. } => {
                if !self.started {
                    self.started = true;
                    let id = if id.starts_with("msg_") { id.clone() } else { format!("msg_{id}") };
                    let model = if self.model.is_empty() { model.clone() } else { self.model.clone() };
                    out.push((
                        "message_start".into(),
                        json!({"type": "message_start", "message": {"id": id, "type": "message", "role": "assistant", "model": model,
                            "content": [], "stop_reason": null, "stop_sequence": null, "usage": {"input_tokens": 0, "output_tokens": 0}}}),
                    ));
                }
            }
            OutputDelta::Text { choice: 0, text } | OutputDelta::Refusal { choice: 0, text } => {
                self.ensure(Open::Text, json!({"type": "text", "text": ""}), &mut out);
                out.push(self.delta(json!({"type": "text_delta", "text": text})));
            }
            OutputDelta::Thinking { choice: 0, text } => {
                self.ensure(Open::Thinking, json!({"type": "thinking", "thinking": ""}), &mut out);
                out.push(self.delta(json!({"type": "thinking_delta", "thinking": text})));
            }
            OutputDelta::ThinkingSignature { choice: 0, signature } => {
                if self.open == Some(Open::Thinking) {
                    out.push(self.delta(json!({"type": "signature_delta", "signature": signature})));
                }
            }
            OutputDelta::ToolCallStart { choice: 0, index, id, name } => {
                self.close(&mut out);
                out.push((
                    "content_block_start".into(),
                    json!({"type": "content_block_start", "index": self.index, "content_block": {"type": "tool_use", "id": id, "name": name, "input": {}}}),
                ));
                self.open = Some(Open::Tool(*index));
            }
            OutputDelta::ToolCallArguments { choice: 0, index, fragment } => {
                if self.open == Some(Open::Tool(*index)) {
                    out.push(self.delta(json!({"type": "input_json_delta", "partial_json": fragment})));
                }
            }
            OutputDelta::Finish { choice: 0, reason } => self.stop = Some(stop_reason(reason).to_string()),
            OutputDelta::Usage { usage } => self.usage = Some(*usage),
            _ => {} // additional choices have no Anthropic representation
        }
        out
    }

    /// Closing events, emitted once the upstream stream has ended successfully.
    pub fn finish(&mut self) -> Vec<(String, Value)> {
        let mut out = Vec::new();
        self.close(&mut out);
        let usage = encode_usage(&self.usage.unwrap_or_default());
        out.push((
            "message_delta".into(),
            json!({"type": "message_delta", "delta": {"stop_reason": self.stop.clone().unwrap_or_else(|| "end_turn".into()), "stop_sequence": null}, "usage": usage}),
        ));
        out.push(("message_stop".into(), json!({"type": "message_stop"})));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Choice;

    #[test]
    fn decodes_messages_request() {
        let conv = decode_request(json!({
            "model": "claude-x", "max_tokens": 100,
            "system": [{"type": "text", "text": "sys", "cache_control": {"type": "ephemeral"}}],
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "hi"}, {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "QQ=="}}]},
                {"role": "assistant", "content": [{"type": "thinking", "thinking": "t", "signature": "s"}, {"type": "tool_use", "id": "tu1", "name": "f", "input": {"a": 1}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "tu1", "content": "res", "is_error": true}, {"type": "text", "text": "thanks"}]}
            ],
            "tools": [{"name": "f", "input_schema": {"type": "object"}}, {"type": "web_search_20250305", "name": "web_search"}],
            "tool_choice": {"type": "any", "disable_parallel_tool_use": true},
            "thinking": {"type": "enabled", "budget_tokens": 2048},
            "stop_sequences": ["X"], "top_k": 4, "metadata": {"user_id": "u1"}, "stream": true, "unknown_x": 1
        }))
        .unwrap();
        assert!(matches!(&conv.system[0], Block::Text { cache_control: Some(_), .. }));
        assert_eq!(conv.turns.len(), 4);
        assert_eq!(conv.turns[2].role, Role::Tool);
        assert!(matches!(&conv.turns[2].blocks[0], Block::ToolResult { is_error: true, .. }));
        assert_eq!(conv.turns[3].role, Role::User);
        assert!(matches!(&conv.turns[1].blocks[1], Block::ToolCall { arguments, .. } if arguments == r#"{"a":1}"#));
        assert_eq!(conv.tools.len(), 1);
        assert_eq!(conv.provider_options["anthropic"]["server_tools"][0]["name"], "web_search");
        assert_eq!((conv.tool_choice.clone(), conv.parallel_tool_calls), (Some(ToolChoice::Required), Some(false)));
        assert_eq!(conv.reasoning.as_ref().unwrap().budget_tokens, Some(2048));
        assert_eq!((conv.generation.max_tokens, conv.generation.top_k), (Some(100), Some(4)));
        assert_eq!(conv.user.as_deref(), Some("u1"));
        assert!(conv.stream && conv.stream_include_usage);
        assert_eq!(conv.extra_params["unknown_x"], 1);
    }

    #[test]
    fn requires_max_tokens_and_messages() {
        assert!(
            decode_request(json!({"model": "m", "messages": [{"role": "user", "content": "x"}]}))
                .unwrap_err()
                .message
                .contains("max_tokens")
        );
        assert!(decode_request(json!({"model": "m", "max_tokens": 5, "messages": []})).is_err());
    }

    #[test]
    fn encodes_response_with_usage_split() {
        let out = ModelOutput {
            id: "abc".into(),
            model: "m".into(),
            choices: vec![Choice {
                index: 0,
                blocks: vec![
                    Block::text("hi"),
                    Block::ToolCall { id: "t".into(), name: "f".into(), arguments: "{\"a\":1}".into() },
                ],
                finish_reason: Some(FinishReason::ToolCalls),
            }],
            usage: Some(Usage {
                prompt_tokens: 100,
                completion_tokens: 5,
                total_tokens: 105,
                cache_read_tokens: 60,
                cache_write_tokens: 10,
                cache_write_1h_tokens: 0,
                ..Default::default()
            }),
            ..Default::default()
        };
        let v = encode_response(&out);
        assert_eq!(v["id"], "msg_abc");
        assert_eq!(v["stop_reason"], "tool_use");
        assert_eq!(v["content"][1], json!({"type": "tool_use", "id": "t", "name": "f", "input": {"a": 1}}));
        assert_eq!(
            v["usage"],
            json!({"input_tokens": 30, "output_tokens": 5, "cache_read_input_tokens": 60, "cache_creation_input_tokens": 10})
        );
    }

    #[test]
    fn stream_events_follow_block_protocol() {
        let mut e = EventEncoder::default();
        let mut evs = Vec::new();
        for d in [
            OutputDelta::Start { id: "x".into(), model: "m".into(), created: 0 },
            OutputDelta::Thinking { choice: 0, text: "hm".into() },
            OutputDelta::ThinkingSignature { choice: 0, signature: "sig".into() },
            OutputDelta::Text { choice: 0, text: "He".into() },
            OutputDelta::Text { choice: 0, text: "llo".into() },
            OutputDelta::ToolCallStart { choice: 0, index: 0, id: "t1".into(), name: "f".into() },
            OutputDelta::ToolCallArguments { choice: 0, index: 0, fragment: "{}".into() },
            OutputDelta::Finish { choice: 0, reason: FinishReason::ToolCalls },
            OutputDelta::Usage { usage: Usage::new(7, 3) },
        ] {
            evs.extend(e.encode(&d));
        }
        evs.extend(e.finish());
        let names: Vec<&str> = evs.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "message_start",
                "content_block_start",
                "content_block_delta",
                "content_block_delta",
                "content_block_stop",
                "content_block_start",
                "content_block_delta",
                "content_block_delta",
                "content_block_stop",
                "content_block_start",
                "content_block_delta",
                "content_block_stop",
                "message_delta",
                "message_stop"
            ]
        );
        assert_eq!(evs[1].1["content_block"]["type"], "thinking");
        assert_eq!(evs[3].1["delta"]["type"], "signature_delta");
        assert_eq!(evs[5].1["index"], 1);
        assert_eq!(evs[9].1["content_block"]["type"], "tool_use");
        assert_eq!(evs[10].1["delta"]["partial_json"], "{}");
        assert_eq!(evs[12].1["delta"]["stop_reason"], "tool_use");
        assert_eq!(evs[12].1["usage"]["output_tokens"], 3);
    }
}
