//! Anthropic Messages API (native).

use std::{collections::HashMap, time::Duration};

use lv_http::SseEvent;
use lv_types::{
    Block, Choice, Conversation, ErrorKind, FinishReason, LvError, MediaSource, ModelOutput, OutputDelta, OutputSpec,
    Role, ToolChoice, TransformReport, Usage,
};
use serde_json::{Map, Value, json};

use crate::{HttpRequest, NativeApi, ProviderAdapter, StreamParser, Target, errors, join_url, resolve_api_key};

const DEFAULT_BASE: &str = "https://api.anthropic.com";
const DEFAULT_VERSION: &str = "2023-06-01";
const DEFAULT_MAX_TOKENS: u32 = 4096;
/// Name of the forced tool used to emulate `json_schema` structured output.
pub const JSON_TOOL_NAME: &str = "json_tool_call";

#[derive(Debug, Clone, Default)]
pub struct AnthropicAdapter;

impl AnthropicAdapter {
    fn headers(&self, conv: Option<&Conversation>, target: &Target) -> Result<Vec<(String, String)>, LvError> {
        let key = resolve_api_key(target, Some("ANTHROPIC_API_KEY")).ok_or_else(|| {
            LvError::new(
                ErrorKind::Authentication,
                "no API key for provider `anthropic`: set `api_key` on the deployment or ANTHROPIC_API_KEY",
            )
            .with_provider("anthropic")
        })?;
        let mut headers = vec![
            ("content-type".to_string(), "application/json".to_string()),
            ("x-api-key".to_string(), key),
            (
                "anthropic-version".to_string(),
                target.api_version.clone().unwrap_or_else(|| DEFAULT_VERSION.to_string()),
            ),
        ];
        let betas: Vec<String> = conv
            .and_then(|c| c.provider_options("anthropic"))
            .and_then(|o| o.get("betas"))
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|b| b.as_str().map(String::from)).collect())
            .unwrap_or_default();
        if !betas.is_empty() {
            headers.push(("anthropic-beta".into(), betas.join(",")));
        }
        headers.extend(target.headers.iter().map(|(k, v)| (k.to_lowercase(), v.clone())));
        Ok(headers)
    }
}

impl ProviderAdapter for AnthropicAdapter {
    fn id(&self) -> &str {
        "anthropic"
    }

    fn build_chat(
        &self,
        conv: &Conversation,
        target: &Target,
        report: &mut TransformReport,
    ) -> Result<HttpRequest, LvError> {
        let base = target.api_base.clone().unwrap_or_else(|| DEFAULT_BASE.to_string());
        Ok(HttpRequest {
            url: join_url(&base, "v1/messages"),
            headers: self.headers(Some(conv), target)?,
            body: encode_request(conv, &target.model, report),
        })
    }

    fn parse_chat(&self, body: &Value, _target: &Target) -> Result<ModelOutput, LvError> {
        parse_response(body)
    }

    fn stream_parser(&self, _target: &Target) -> Box<dyn StreamParser> {
        Box::new(AnthropicStreamParser::default())
    }

    fn classify_error(&self, status: u16, retry_after: Option<Duration>, body: &str) -> LvError {
        classify_error(status, retry_after, body)
    }

    fn supports_native(&self, api: NativeApi, _path: &str) -> bool {
        api == NativeApi::Anthropic
    }

    fn anthropic_endpoint(&self, target: &Target, path: &str) -> Result<(String, Vec<(String, String)>), LvError> {
        let base = target.api_base.clone().unwrap_or_else(|| DEFAULT_BASE.to_string());
        Ok((join_url(&base, &format!("v1/{path}")), self.headers(None, target)?))
    }

    fn pass_through(
        &self,
        target: &Target,
        _method: &str,
        path: &str,
        _body: &[u8],
    ) -> Result<(String, Vec<(String, String)>), LvError> {
        let base = target.api_base.clone().unwrap_or_else(|| DEFAULT_BASE.to_string());
        // The caller's own `anthropic-version` and `anthropic-beta` go through as sent.
        let headers = self
            .headers(None, target)?
            .into_iter()
            .filter(|(k, _)| k != "content-type" && k != "anthropic-version")
            .collect();
        Ok((join_url(&base, path), headers))
    }
}

pub fn classify_error(status: u16, retry_after: Option<Duration>, body: &str) -> LvError {
    let parsed: Option<Value> = serde_json::from_str(body).ok();
    let err = parsed.as_ref().and_then(|v| v.get("error"));
    let etype = err.and_then(|e| e.get("type")).and_then(Value::as_str);
    let message = err
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .map(String::from)
        .unwrap_or_else(|| errors::truncate(body));
    let kind = match etype {
        Some("overloaded_error") => ErrorKind::ServiceUnavailable,
        Some("rate_limit_error") => ErrorKind::RateLimit,
        Some("authentication_error") => ErrorKind::Authentication,
        Some("permission_error") => ErrorKind::PermissionDenied,
        Some("not_found_error") => ErrorKind::NotFound,
        Some("request_too_large") => ErrorKind::ContextWindowExceeded,
        // `api_error` and unknown types: the HTTP status is the better signal.
        _ => errors::classify(status, &message, etype),
    };
    LvError::new(kind, message).with_provider("anthropic").with_upstream_status(status).with_retry_after(retry_after)
}

// ---------------------------------------------------------------------------------------------
// Request encoding
// ---------------------------------------------------------------------------------------------

pub fn encode_request(conv: &Conversation, model: &str, report: &mut TransformReport) -> Value {
    let mut system: Vec<Value> = conv.system.iter().filter_map(|b| encode_block(b, report)).collect();
    let mut messages: Vec<(&'static str, Vec<Value>)> = Vec::new();
    for turn in &conv.turns {
        let role = match turn.role {
            Role::System => {
                report.emulate("system_message_moved_to_top");
                system.extend(turn.blocks.iter().filter_map(|b| encode_block(b, report)));
                continue;
            }
            Role::User | Role::Tool => "user",
            Role::Assistant => "assistant",
        };
        if turn.name.is_some() {
            report.drop("message.name");
        }
        let content: Vec<Value> = turn.blocks.iter().filter_map(|b| encode_block(b, report)).collect();
        if content.is_empty() {
            continue;
        }
        // Anthropic requires alternating roles: merge consecutive same-role turns.
        match messages.last_mut() {
            Some((last_role, last)) if *last_role == role => last.extend(content),
            _ => messages.push((role, content)),
        }
    }

    let mut body = Map::new();
    body.insert("model".into(), model.into());
    body.insert(
        "messages".into(),
        Value::Array(messages.into_iter().map(|(role, content)| json!({"role": role, "content": content})).collect()),
    );
    if !system.is_empty() {
        let plain = system.iter().all(|b| b["type"] == "text" && b.get("cache_control").is_none());
        body.insert(
            "system".into(),
            if plain {
                Value::String(system.iter().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n"))
            } else {
                Value::Array(system)
            },
        );
    }

    let g = &conv.generation;
    let mut max_tokens = g.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS);
    if let Some(budget) = thinking_budget(conv, report) {
        if budget >= max_tokens {
            max_tokens = budget + DEFAULT_MAX_TOKENS;
            report.emulate("max_tokens_raised_above_thinking_budget");
        }
        body.insert("thinking".into(), json!({"type": "enabled", "budget_tokens": budget}));
    }
    body.insert("max_tokens".into(), max_tokens.into());
    if let Some(t) = g.temperature {
        body.insert("temperature".into(), t.into());
    }
    if let Some(p) = g.top_p {
        body.insert("top_p".into(), p.into());
    }
    if let Some(k) = g.top_k {
        body.insert("top_k".into(), k.into());
    }
    if !g.stop.is_empty() {
        body.insert("stop_sequences".into(), json!(g.stop));
    }
    for (present, name) in [
        (g.presence_penalty.is_some(), "presence_penalty"),
        (g.frequency_penalty.is_some(), "frequency_penalty"),
        (g.seed.is_some(), "seed"),
        (g.n.is_some_and(|n| n > 1), "n"),
        (g.logit_bias.is_some(), "logit_bias"),
        (g.logprobs.is_some(), "logprobs"),
    ] {
        if present {
            report.drop(name);
        }
    }

    let mut tools: Vec<Value> = conv
        .tools
        .iter()
        .map(|t| {
            let mut tool = json!({"name": t.name, "input_schema": t.parameters});
            if let Some(d) = &t.description {
                tool["description"] = d.clone().into();
            }
            tool
        })
        .collect();
    let mut tool_choice = conv.tool_choice.as_ref().map(|c| match c {
        ToolChoice::Auto => json!({"type": "auto"}),
        ToolChoice::None => json!({"type": "none"}),
        ToolChoice::Required => json!({"type": "any"}),
        ToolChoice::Tool(name) => json!({"type": "tool", "name": name}),
    });
    match &conv.output {
        OutputSpec::Text => {}
        OutputSpec::JsonObject => report.drop("response_format.json_object"),
        OutputSpec::JsonSchema { schema, .. } => {
            report.emulate("json_schema_via_forced_tool");
            tools.push(json!({"name": JSON_TOOL_NAME, "description": "Respond with JSON matching this schema.", "input_schema": schema}));
            tool_choice = Some(json!({"type": "tool", "name": JSON_TOOL_NAME}));
        }
    }
    if conv.parallel_tool_calls == Some(false) {
        let choice = tool_choice.get_or_insert_with(|| json!({"type": "auto"}));
        choice["disable_parallel_tool_use"] = true.into();
    }
    if !tools.is_empty() {
        body.insert("tools".into(), Value::Array(tools));
    }
    if let Some(c) = tool_choice {
        body.insert("tool_choice".into(), c);
    }
    if let Some(user) = &conv.user {
        body.insert("metadata".into(), json!({"user_id": user}));
    }
    if conv.stream {
        body.insert("stream".into(), true.into());
    }
    for k in conv.extra_params.keys() {
        report.drop(k.clone());
    }
    if let Some(opts) = conv.provider_options("anthropic") {
        for (k, v) in opts {
            if k == "server_tools" {
                let tools = body.entry("tools").or_insert_with(|| Value::Array(vec![]));
                if let (Value::Array(t), Value::Array(extra)) = (tools, v) {
                    t.extend(extra.iter().cloned());
                }
            } else if k != "betas" {
                body.insert(k.clone(), v.clone());
            }
        }
    }
    Value::Object(body)
}

/// Maps `reasoning` to an Anthropic thinking budget. Effort levels use the same budgets as other
/// gateways (low 1024, medium 2048, high 4096) so behaviour is predictable when switching.
fn thinking_budget(conv: &Conversation, report: &mut TransformReport) -> Option<u32> {
    let r = conv.reasoning.as_ref()?;
    if let Some(b) = r.budget_tokens {
        return Some(b.max(1024));
    }
    let budget = match r.effort.as_deref()? {
        "none" => return None,
        "minimal" | "low" => 1024,
        "medium" => 2048,
        _ => 4096,
    };
    report.emulate("reasoning_effort_as_thinking_budget");
    Some(budget)
}

fn encode_block(block: &Block, report: &mut TransformReport) -> Option<Value> {
    let v = match block {
        Block::Text { text, cache_control } => {
            if text.is_empty() {
                return None;
            }
            let mut v = json!({"type": "text", "text": text});
            if let Some(cc) = cache_control {
                v["cache_control"] = serde_json::to_value(cc).ok()?;
            }
            return Some(v);
        }
        Block::Image { source, .. } => json!({"type": "image", "source": encode_source(source)}),
        Block::Document { source, .. } => json!({"type": "document", "source": encode_source(source)}),
        Block::Audio { .. } => {
            report.drop("audio_input");
            return None;
        }
        Block::Thinking { text, signature, redacted } => {
            if *redacted {
                json!({"type": "redacted_thinking", "data": text})
            } else if let Some(sig) = signature {
                json!({"type": "thinking", "thinking": text, "signature": sig})
            } else {
                // Anthropic rejects thinking blocks without the signature it issued.
                report.drop("unsigned_thinking_blocks");
                return None;
            }
        }
        Block::ToolCall { id, name, arguments } => {
            let input: Value = serde_json::from_str(arguments).unwrap_or_else(|_| {
                report.drop("invalid_tool_call_arguments");
                json!({})
            });
            json!({"type": "tool_use", "id": id, "name": name, "input": input})
        }
        Block::ToolResult { tool_call_id, content, is_error } => {
            let inner: Vec<Value> = content.iter().filter_map(|b| encode_block(b, report)).collect();
            let mut v = json!({"type": "tool_result", "tool_use_id": tool_call_id, "content": inner});
            if *is_error {
                v["is_error"] = true.into();
            }
            v
        }
        Block::Refusal { text } => json!({"type": "text", "text": text}),
        Block::Opaque { provider, raw } if provider == "anthropic" => raw.clone(),
        Block::Opaque { provider, .. } => {
            report.drop(format!("opaque_block.{provider}"));
            return None;
        }
    };
    Some(v)
}

fn encode_source(source: &MediaSource) -> Value {
    match source {
        MediaSource::Base64 { media_type, data } => json!({"type": "base64", "media_type": media_type, "data": data}),
        MediaSource::Url { url } => json!({"type": "url", "url": url}),
        MediaSource::FileId { file_id } => json!({"type": "file", "file_id": file_id}),
    }
}

// ---------------------------------------------------------------------------------------------
// Response parsing
// ---------------------------------------------------------------------------------------------

pub fn parse_response(body: &Value) -> Result<ModelOutput, LvError> {
    let content = body
        .get("content")
        .and_then(Value::as_array)
        .ok_or_else(|| LvError::internal("anthropic response has no `content`").with_provider("anthropic"))?;
    let mut blocks = Vec::new();
    let mut json_emulated = false;
    for b in content {
        match b.get("type").and_then(Value::as_str) {
            Some("text") => blocks.push(Block::text(b["text"].as_str().unwrap_or_default())),
            Some("thinking") => blocks.push(Block::Thinking {
                text: b["thinking"].as_str().unwrap_or_default().to_string(),
                signature: b.get("signature").and_then(Value::as_str).map(String::from),
                redacted: false,
            }),
            Some("redacted_thinking") => blocks.push(Block::Thinking {
                text: b["data"].as_str().unwrap_or_default().to_string(),
                signature: None,
                redacted: true,
            }),
            Some("tool_use") if b["name"] == JSON_TOOL_NAME => {
                json_emulated = true;
                blocks.push(Block::text(b["input"].to_string()));
            }
            Some("tool_use") => blocks.push(Block::ToolCall {
                id: b["id"].as_str().unwrap_or_default().to_string(),
                name: b["name"].as_str().unwrap_or_default().to_string(),
                arguments: b.get("input").map(Value::to_string).unwrap_or_else(|| "{}".into()),
            }),
            _ => blocks.push(Block::Opaque { provider: "anthropic".into(), raw: b.clone() }),
        }
    }
    let finish_reason = body
        .get("stop_reason")
        .and_then(Value::as_str)
        .map(|r| if json_emulated && r == "tool_use" { FinishReason::Stop } else { parse_stop_reason(r) });
    Ok(ModelOutput {
        id: body.get("id").and_then(Value::as_str).unwrap_or_default().to_string(),
        model: body.get("model").and_then(Value::as_str).unwrap_or_default().to_string(),
        created: now_secs(),
        choices: vec![Choice { index: 0, blocks, finish_reason }],
        usage: body.get("usage").map(|u| parse_usage(u, None)),
        ..Default::default()
    })
}

fn parse_stop_reason(r: &str) -> FinishReason {
    match r {
        "end_turn" | "stop_sequence" | "pause_turn" => FinishReason::Stop,
        "max_tokens" | "model_context_window_exceeded" => FinishReason::Length,
        "tool_use" => FinishReason::ToolCalls,
        "refusal" => FinishReason::ContentFilter,
        other => FinishReason::Other(other.to_string()),
    }
}

/// Anthropic reports uncached input separately from cache reads/writes; the IR counts all input
/// in `prompt_tokens`. `base` carries the `message_start` usage when parsing a `message_delta`.
fn parse_usage(u: &Value, base: Option<&Usage>) -> Usage {
    let n = |k: &str| u.get(k).and_then(Value::as_u64);
    let input =
        n("input_tokens").or(base.map(|b| b.prompt_tokens - b.cache_read_tokens - b.cache_write_tokens)).unwrap_or(0);
    let cache_read = n("cache_read_input_tokens").or(base.map(|b| b.cache_read_tokens)).unwrap_or(0);
    let cache_write = n("cache_creation_input_tokens").or(base.map(|b| b.cache_write_tokens)).unwrap_or(0);
    let cache_write_1h = u
        .pointer("/cache_creation/ephemeral_1h_input_tokens")
        .and_then(Value::as_u64)
        .or(base.map(|b| b.cache_write_1h_tokens))
        .unwrap_or(0);
    let output = n("output_tokens").unwrap_or(0);
    let prompt = input + cache_read + cache_write;
    Usage {
        prompt_tokens: prompt,
        completion_tokens: output,
        total_tokens: prompt + output,
        cache_read_tokens: cache_read,
        cache_write_tokens: cache_write,
        cache_write_1h_tokens: cache_write_1h,
        reasoning_tokens: 0,
        estimated: false,
        ..Default::default()
    }
}

fn now_secs() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

// ---------------------------------------------------------------------------------------------
// Streaming
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
enum BlockKind {
    Text,
    Thinking,
    Tool(u32),
    JsonTool,
    Other,
}

#[derive(Default)]
struct AnthropicStreamParser {
    blocks: HashMap<u64, BlockKind>,
    next_tool: u32,
    start_usage: Option<Usage>,
    json_emulated: bool,
}

impl StreamParser for AnthropicStreamParser {
    fn parse(&mut self, event: &SseEvent) -> Result<Option<Vec<OutputDelta>>, LvError> {
        if event.data.trim().is_empty() {
            return Ok(Some(vec![]));
        }
        let data: Value = serde_json::from_str(&event.data).map_err(|e| {
            LvError::new(ErrorKind::ApiConnection, format!("malformed stream event: {e}")).with_provider("anthropic")
        })?;
        let kind = event.event.as_deref().or_else(|| data.get("type").and_then(Value::as_str)).unwrap_or_default();
        let mut out = Vec::new();
        match kind {
            "message_start" => {
                let msg = &data["message"];
                out.push(OutputDelta::Start {
                    id: msg["id"].as_str().unwrap_or_default().to_string(),
                    model: msg["model"].as_str().unwrap_or_default().to_string(),
                    created: now_secs(),
                });
                self.start_usage = msg.get("usage").map(|u| parse_usage(u, None));
            }
            "content_block_start" => {
                let index = data["index"].as_u64().unwrap_or(0);
                let block = &data["content_block"];
                let kind = match block["type"].as_str() {
                    Some("text") => {
                        if let Some(t) = block["text"].as_str().filter(|t| !t.is_empty()) {
                            out.push(OutputDelta::Text { choice: 0, text: t.to_string() });
                        }
                        BlockKind::Text
                    }
                    Some("thinking") => BlockKind::Thinking,
                    Some("tool_use") if block["name"] == JSON_TOOL_NAME => {
                        self.json_emulated = true;
                        BlockKind::JsonTool
                    }
                    Some("tool_use") => {
                        let idx = self.next_tool;
                        self.next_tool += 1;
                        out.push(OutputDelta::ToolCallStart {
                            choice: 0,
                            index: idx,
                            id: block["id"].as_str().unwrap_or_default().to_string(),
                            name: block["name"].as_str().unwrap_or_default().to_string(),
                        });
                        BlockKind::Tool(idx)
                    }
                    _ => BlockKind::Other,
                };
                self.blocks.insert(index, kind);
            }
            "content_block_delta" => {
                let index = data["index"].as_u64().unwrap_or(0);
                let delta = &data["delta"];
                let kind = self.blocks.get(&index).copied().unwrap_or(BlockKind::Text);
                match (delta["type"].as_str(), kind) {
                    (Some("text_delta"), _) => out.push(OutputDelta::Text {
                        choice: 0,
                        text: delta["text"].as_str().unwrap_or_default().to_string(),
                    }),
                    (Some("thinking_delta"), _) => out.push(OutputDelta::Thinking {
                        choice: 0,
                        text: delta["thinking"].as_str().unwrap_or_default().to_string(),
                    }),
                    (Some("signature_delta"), _) => out.push(OutputDelta::ThinkingSignature {
                        choice: 0,
                        signature: delta["signature"].as_str().unwrap_or_default().to_string(),
                    }),
                    (Some("input_json_delta"), BlockKind::Tool(idx)) => out.push(OutputDelta::ToolCallArguments {
                        choice: 0,
                        index: idx,
                        fragment: delta["partial_json"].as_str().unwrap_or_default().to_string(),
                    }),
                    (Some("input_json_delta"), BlockKind::JsonTool) => out.push(OutputDelta::Text {
                        choice: 0,
                        text: delta["partial_json"].as_str().unwrap_or_default().to_string(),
                    }),
                    _ => {}
                }
            }
            "message_delta" => {
                if let Some(r) = data["delta"]["stop_reason"].as_str() {
                    let reason =
                        if self.json_emulated && r == "tool_use" { FinishReason::Stop } else { parse_stop_reason(r) };
                    out.push(OutputDelta::Finish { choice: 0, reason });
                }
                if let Some(u) = data.get("usage") {
                    out.push(OutputDelta::Usage { usage: parse_usage(u, self.start_usage.as_ref()) });
                }
            }
            "message_stop" => return Ok(None),
            "error" => {
                let status = match data["error"]["type"].as_str() {
                    Some("overloaded_error") => 529,
                    Some("rate_limit_error") => 429,
                    _ => 500,
                };
                return Err(classify_error(status, None, &data.to_string()));
            }
            _ => {} // ping, content_block_stop, unknown future events
        }
        Ok(Some(out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lv_types::wire::openai_chat::decode_request;

    fn conv(v: Value) -> Conversation {
        decode_request(v).unwrap()
    }

    #[test]
    fn encodes_messages_tools_and_system() {
        let c = conv(json!({
            "model": "claude",
            "messages": [
                {"role": "system", "content": "sys"},
                {"role": "user", "content": [{"type": "text", "text": "look"}, {"type": "image_url", "image_url": {"url": "data:image/png;base64,QQ=="}}]},
                {"role": "assistant", "content": "calling", "tool_calls": [{"id": "t1", "type": "function", "function": {"name": "f", "arguments": "{\"a\":1}"}}]},
                {"role": "tool", "tool_call_id": "t1", "content": "res1"},
                {"role": "user", "content": "thanks"}
            ],
            "tools": [{"type": "function", "function": {"name": "f", "description": "d", "parameters": {"type": "object"}}}],
            "tool_choice": "required",
            "parallel_tool_calls": false,
            "stop": ["X"],
            "user": "u1",
            "seed": 3
        }));
        let mut report = TransformReport::default();
        let body = encode_request(&c, "claude-sonnet", &mut report);
        assert_eq!(body["system"], "sys");
        assert_eq!(body["max_tokens"], 4096);
        let msgs = body["messages"].as_array().unwrap();
        // tool result and the following user text are merged into one user turn
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[0]["content"][1]["source"]["type"], "base64");
        assert_eq!(msgs[1]["content"][1], json!({"type": "tool_use", "id": "t1", "name": "f", "input": {"a": 1}}));
        assert_eq!(msgs[2]["role"], "user");
        assert_eq!(msgs[2]["content"][0]["type"], "tool_result");
        assert_eq!(msgs[2]["content"][1]["text"], "thanks");
        assert_eq!(body["tools"][0]["input_schema"], json!({"type": "object"}));
        assert_eq!(body["tool_choice"], json!({"type": "any", "disable_parallel_tool_use": true}));
        assert_eq!(body["stop_sequences"], json!(["X"]));
        assert_eq!(body["metadata"]["user_id"], "u1");
        assert_eq!(report.dropped, vec!["seed"]);
    }

    #[test]
    fn json_schema_is_emulated_with_forced_tool_and_unwrapped() {
        let c = conv(json!({
            "model": "m", "messages": [{"role": "user", "content": "q"}],
            "response_format": {"type": "json_schema", "json_schema": {"name": "r", "schema": {"type": "object"}}}
        }));
        let mut report = TransformReport::default();
        let body = encode_request(&c, "m", &mut report);
        assert_eq!(body["tool_choice"]["name"], JSON_TOOL_NAME);
        assert_eq!(report.emulated, vec!["json_schema_via_forced_tool"]);
        let out = parse_response(&json!({
            "id": "msg_1", "model": "m", "stop_reason": "tool_use",
            "content": [{"type": "tool_use", "id": "x", "name": JSON_TOOL_NAME, "input": {"ok": true}}],
            "usage": {"input_tokens": 5, "output_tokens": 2}
        }))
        .unwrap();
        assert_eq!(out.text(), r#"{"ok":true}"#);
        assert_eq!(out.choices[0].finish_reason, Some(FinishReason::Stop));
    }

    #[test]
    fn reasoning_maps_to_thinking_budget() {
        let c = conv(
            json!({"model": "m", "messages": [{"role": "user", "content": "q"}], "reasoning_effort": "high", "max_tokens": 1000}),
        );
        let mut report = TransformReport::default();
        let body = encode_request(&c, "m", &mut report);
        assert_eq!(body["thinking"], json!({"type": "enabled", "budget_tokens": 4096}));
        assert_eq!(body["max_tokens"], 8192);
        assert!(report.emulated.contains(&"reasoning_effort_as_thinking_budget".to_string()));
    }

    #[test]
    fn mid_conversation_system_is_moved_and_reported() {
        let c = conv(json!({"model": "m", "messages": [
            {"role": "user", "content": "a"}, {"role": "system", "content": "late"}, {"role": "user", "content": "b"}
        ]}));
        let mut report = TransformReport::default();
        let body = encode_request(&c, "m", &mut report);
        assert_eq!(body["system"], "late");
        assert_eq!(body["messages"].as_array().unwrap().len(), 1);
        assert_eq!(report.emulated, vec!["system_message_moved_to_top"]);
    }

    #[test]
    fn parses_response_with_thinking_tools_and_cache_usage() {
        let out = parse_response(&json!({
            "id": "msg_1", "model": "claude", "stop_reason": "tool_use",
            "content": [
                {"type": "thinking", "thinking": "hmm", "signature": "sig"},
                {"type": "text", "text": "let me check"},
                {"type": "tool_use", "id": "t1", "name": "f", "input": {"a": 1}},
                {"type": "server_tool_use", "id": "s1", "name": "web_search", "input": {}}
            ],
            "usage": {"input_tokens": 10, "output_tokens": 5, "cache_read_input_tokens": 100, "cache_creation_input_tokens": 20}
        }))
        .unwrap();
        let c = &out.choices[0];
        assert_eq!(c.finish_reason, Some(FinishReason::ToolCalls));
        assert!(matches!(&c.blocks[0], Block::Thinking { signature: Some(s), .. } if s == "sig"));
        assert!(matches!(&c.blocks[2], Block::ToolCall { arguments, .. } if arguments == r#"{"a":1}"#));
        assert!(matches!(&c.blocks[3], Block::Opaque { .. }));
        let u = out.usage.unwrap();
        assert_eq!(
            (u.prompt_tokens, u.completion_tokens, u.cache_read_tokens, u.cache_write_tokens),
            (130, 5, 100, 20)
        );
    }

    #[test]
    fn signed_thinking_round_trips_and_unsigned_is_dropped() {
        let mut c = conv(json!({"model": "m", "messages": [{"role": "user", "content": "q"}]}));
        c.turns.push(lv_types::Turn::new(
            Role::Assistant,
            vec![
                Block::Thinking { text: "t".into(), signature: Some("s".into()), redacted: false },
                Block::Thinking { text: "u".into(), signature: None, redacted: false },
                Block::text("answer"),
            ],
        ));
        let mut report = TransformReport::default();
        let body = encode_request(&c, "m", &mut report);
        assert_eq!(body["messages"][1]["content"][0], json!({"type": "thinking", "thinking": "t", "signature": "s"}));
        assert_eq!(body["messages"][1]["content"].as_array().unwrap().len(), 2);
        assert_eq!(report.dropped, vec!["unsigned_thinking_blocks"]);
    }

    #[test]
    fn stream_events_become_deltas() {
        let events = [
            (
                "message_start",
                json!({"type": "message_start", "message": {"id": "msg_1", "model": "claude", "usage": {"input_tokens": 12, "cache_read_input_tokens": 3, "output_tokens": 1}}}),
            ),
            (
                "content_block_start",
                json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": ""}}),
            ),
            (
                "content_block_delta",
                json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "hm"}}),
            ),
            (
                "content_block_delta",
                json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "sg"}}),
            ),
            (
                "content_block_start",
                json!({"type": "content_block_start", "index": 1, "content_block": {"type": "text", "text": ""}}),
            ),
            (
                "content_block_delta",
                json!({"type": "content_block_delta", "index": 1, "delta": {"type": "text_delta", "text": "Hi"}}),
            ),
            (
                "content_block_start",
                json!({"type": "content_block_start", "index": 2, "content_block": {"type": "tool_use", "id": "t1", "name": "f", "input": {}}}),
            ),
            (
                "content_block_delta",
                json!({"type": "content_block_delta", "index": 2, "delta": {"type": "input_json_delta", "partial_json": "{\"a\""}}),
            ),
            ("ping", json!({"type": "ping"})),
            (
                "message_delta",
                json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 9}}),
            ),
        ];
        let mut p = AnthropicStreamParser::default();
        let mut deltas = Vec::new();
        for (name, data) in &events {
            let ev = SseEvent { event: Some(name.to_string()), data: data.to_string(), id: None };
            deltas.extend(p.parse(&ev).unwrap().unwrap());
        }
        assert!(matches!(&deltas[0], OutputDelta::Start { id, .. } if id == "msg_1"));
        assert_eq!(deltas[1], OutputDelta::Thinking { choice: 0, text: "hm".into() });
        assert_eq!(deltas[2], OutputDelta::ThinkingSignature { choice: 0, signature: "sg".into() });
        assert_eq!(deltas[3], OutputDelta::Text { choice: 0, text: "Hi".into() });
        assert_eq!(deltas[4], OutputDelta::ToolCallStart { choice: 0, index: 0, id: "t1".into(), name: "f".into() });
        assert_eq!(deltas[5], OutputDelta::ToolCallArguments { choice: 0, index: 0, fragment: "{\"a\"".into() });
        assert_eq!(deltas[6], OutputDelta::Finish { choice: 0, reason: FinishReason::ToolCalls });
        let OutputDelta::Usage { usage } = &deltas[7] else { panic!("expected usage") };
        assert_eq!((usage.prompt_tokens, usage.completion_tokens, usage.cache_read_tokens), (15, 9, 3));
        let stop =
            SseEvent { event: Some("message_stop".into()), data: "{\"type\":\"message_stop\"}".into(), id: None };
        assert!(p.parse(&stop).unwrap().is_none());
    }

    #[test]
    fn stream_error_event_is_classified() {
        let mut p = AnthropicStreamParser::default();
        let ev = SseEvent {
            event: Some("error".into()),
            data: json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}}).to_string(),
            id: None,
        };
        let err = p.parse(&ev).unwrap_err();
        assert_eq!(err.kind, ErrorKind::ServiceUnavailable);
    }

    #[test]
    fn error_bodies() {
        let e = classify_error(
            400,
            None,
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: 250000 tokens > 200000 maximum"}}"#,
        );
        assert_eq!(e.kind, ErrorKind::ContextWindowExceeded);
        let e =
            classify_error(529, None, r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#);
        assert_eq!(e.kind, ErrorKind::ServiceUnavailable);
        let e = classify_error(
            401,
            None,
            r#"{"type":"error","error":{"type":"authentication_error","message":"invalid x-api-key"}}"#,
        );
        assert_eq!(e.kind, ErrorKind::Authentication);
    }

    #[test]
    fn headers_include_version_and_betas() {
        let mut c = conv(json!({"model": "m", "messages": [{"role": "user", "content": "q"}]}));
        c.provider_options
            .insert("anthropic".into(), json!({"betas": ["a-1", "b-2"], "top_k": 2}).as_object().unwrap().clone());
        let t = Target { model: "claude".into(), api_key: Some(crate::Secret::new("k")), ..Default::default() };
        let req = AnthropicAdapter.build_chat(&c, &t, &mut TransformReport::default()).unwrap();
        assert_eq!(req.url, "https://api.anthropic.com/v1/messages");
        assert!(req.headers.contains(&("anthropic-version".into(), "2023-06-01".into())));
        assert!(req.headers.contains(&("anthropic-beta".into(), "a-1,b-2".into())));
        assert_eq!(req.body["top_k"], 2);
        assert!(req.body.get("betas").is_none());
    }
}
