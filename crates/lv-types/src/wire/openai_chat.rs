//! OpenAI Chat Completions wire format.
//!
//! This one format is used in both directions:
//! - ingress: [`decode_request`] / [`encode_response`] / [`ChunkEncoder`] for clients calling
//!   `/v1/chat/completions`;
//! - egress: [`encode_request`] / [`parse_response`] / [`ChunkParser`] for OpenAI and every
//!   OpenAI-compatible provider.

use std::collections::{BTreeMap, HashMap};

use serde_json::{Map, Value, json};

use super::{opt_f64, opt_str, opt_u32, put};
use crate::{
    Block, CacheControl, Choice, Conversation, FinishReason, GenerationParams, LvError, MediaSource, ModelOutput,
    OutputDelta, OutputSpec, ReasoningSpec, Role, ToolChoice, ToolDef, TransformReport, Turn, Usage,
};

/// Top-level request keys the codec understands; everything else lands in `extra_params`.
const KNOWN_KEYS: &[&str] = &[
    "model",
    "messages",
    "temperature",
    "top_p",
    "top_k",
    "n",
    "stream",
    "stream_options",
    "stop",
    "max_tokens",
    "max_completion_tokens",
    "presence_penalty",
    "frequency_penalty",
    "logit_bias",
    "user",
    "tools",
    "tool_choice",
    "parallel_tool_calls",
    "response_format",
    "seed",
    "reasoning_effort",
    "thinking",
    "logprobs",
    "top_logprobs",
    "metadata",
    "provider_options",
];

// ---------------------------------------------------------------------------------------------
// Requests
// ---------------------------------------------------------------------------------------------

pub fn decode_request(body: Value) -> Result<Conversation, LvError> {
    let Value::Object(mut obj) = body else {
        return Err(LvError::bad_request("request body must be a JSON object"));
    };
    let model = match obj.get("model") {
        Some(Value::String(m)) if !m.is_empty() => m.clone(),
        _ => return Err(LvError::bad_request("`model` is required").with_param("model")),
    };
    let messages = match obj.get("messages") {
        Some(Value::Array(m)) if !m.is_empty() => m.clone(),
        _ => {
            return Err(LvError::bad_request("`messages` must be a non-empty array").with_param("messages"));
        }
    };

    let mut conv = Conversation { model, ..Default::default() };
    for (i, msg) in messages.into_iter().enumerate() {
        decode_message(&mut conv, msg).map_err(|e| e.with_param(format!("messages[{i}]")))?;
    }

    conv.generation = GenerationParams {
        max_tokens: opt_u32(&obj, "max_completion_tokens").or_else(|| opt_u32(&obj, "max_tokens")),
        temperature: opt_f64(&obj, "temperature"),
        top_p: opt_f64(&obj, "top_p"),
        top_k: opt_u32(&obj, "top_k"),
        stop: match obj.get("stop") {
            Some(Value::String(s)) => vec![s.clone()],
            Some(Value::Array(a)) => a.iter().filter_map(|s| s.as_str().map(String::from)).collect(),
            _ => vec![],
        },
        presence_penalty: opt_f64(&obj, "presence_penalty"),
        frequency_penalty: opt_f64(&obj, "frequency_penalty"),
        seed: obj.get("seed").and_then(Value::as_i64),
        n: opt_u32(&obj, "n"),
        logit_bias: obj.get("logit_bias").and_then(Value::as_object).cloned(),
        logprobs: obj.get("logprobs").and_then(Value::as_bool),
        top_logprobs: opt_u32(&obj, "top_logprobs"),
    };
    conv.stream = obj.get("stream").and_then(Value::as_bool).unwrap_or(false);
    conv.stream_include_usage =
        obj.get("stream_options").and_then(|o| o.get("include_usage")).and_then(Value::as_bool).unwrap_or(false);
    conv.user = opt_str(&obj, "user");
    conv.metadata = obj.get("metadata").and_then(Value::as_object).cloned().unwrap_or_default();
    conv.parallel_tool_calls = obj.get("parallel_tool_calls").and_then(Value::as_bool);

    if let Some(tools) = obj.get("tools") {
        conv.tools = decode_tools(tools)?;
    }
    if let Some(choice) = obj.get("tool_choice") {
        conv.tool_choice = Some(decode_tool_choice(choice)?);
    }
    if let Some(rf) = obj.get("response_format") {
        conv.output = decode_response_format(rf)?;
    }

    let effort = opt_str(&obj, "reasoning_effort");
    let budget = obj.get("thinking").and_then(|t| t.get("budget_tokens")).and_then(Value::as_u64).map(|b| b as u32);
    if effort.is_some() || budget.is_some() {
        conv.reasoning = Some(ReasoningSpec { effort, budget_tokens: budget });
    }

    if let Some(po) = obj.get("provider_options") {
        let Some(po) = po.as_object() else {
            return Err(LvError::bad_request("`provider_options` must be an object").with_param("provider_options"));
        };
        let mut map = BTreeMap::new();
        for (provider, opts) in po {
            let Some(opts) = opts.as_object() else {
                return Err(LvError::bad_request(format!("`provider_options.{provider}` must be an object"))
                    .with_param("provider_options"));
            };
            map.insert(provider.clone(), opts.clone());
        }
        conv.provider_options = map;
    }

    obj.retain(|k, _| !KNOWN_KEYS.contains(&k.as_str()));
    conv.extra_params = obj;
    Ok(conv)
}

fn decode_message(conv: &mut Conversation, msg: Value) -> Result<(), LvError> {
    let Value::Object(msg) = msg else {
        return Err(LvError::bad_request("each message must be an object"));
    };
    let role = msg.get("role").and_then(Value::as_str).unwrap_or_default();
    let name = opt_str(&msg, "name");
    match role {
        "system" | "developer" => {
            let blocks = decode_content(msg.get("content"))?;
            if conv.turns.is_empty() {
                conv.system.extend(blocks);
            } else {
                conv.turns.push(Turn { role: Role::System, blocks, name });
            }
        }
        "user" => {
            let blocks = decode_content(msg.get("content"))?;
            conv.turns.push(Turn { role: Role::User, blocks, name });
        }
        "assistant" => {
            let mut blocks = Vec::new();
            if let Some(reasoning) = msg.get("reasoning_content").and_then(Value::as_str) {
                blocks.push(Block::Thinking { text: reasoning.to_string(), signature: None, redacted: false });
            }
            blocks.extend(decode_content(msg.get("content"))?);
            if let Some(refusal) = msg.get("refusal").and_then(Value::as_str) {
                blocks.push(Block::Refusal { text: refusal.to_string() });
            }
            if let Some(Value::Array(calls)) = msg.get("tool_calls") {
                for call in calls {
                    let id = call.get("id").and_then(Value::as_str).unwrap_or_default();
                    let func = call.get("function").cloned().unwrap_or(Value::Null);
                    let fname = func
                        .get("name")
                        .and_then(Value::as_str)
                        .ok_or_else(|| LvError::bad_request("tool_calls[].function.name is required"))?;
                    blocks.push(Block::ToolCall {
                        id: id.to_string(),
                        name: fname.to_string(),
                        arguments: func.get("arguments").and_then(Value::as_str).unwrap_or("{}").to_string(),
                    });
                }
            }
            conv.turns.push(Turn { role: Role::Assistant, blocks, name });
        }
        "tool" => {
            let tool_call_id = opt_str(&msg, "tool_call_id")
                .ok_or_else(|| LvError::bad_request("tool messages require `tool_call_id`"))?;
            let content = decode_content(msg.get("content"))?;
            conv.turns.push(Turn {
                role: Role::Tool,
                blocks: vec![Block::ToolResult { tool_call_id, content, is_error: false }],
                name,
            });
        }
        other => {
            return Err(LvError::bad_request(format!("unsupported message role `{other}`")));
        }
    }
    Ok(())
}

fn decode_content(content: Option<&Value>) -> Result<Vec<Block>, LvError> {
    match content {
        None | Some(Value::Null) => Ok(vec![]),
        Some(Value::String(s)) => Ok(vec![Block::text(s.clone())]),
        Some(Value::Array(parts)) => parts.iter().map(decode_part).collect(),
        Some(_) => Err(LvError::bad_request("message content must be a string or an array of parts")),
    }
}

fn decode_part(part: &Value) -> Result<Block, LvError> {
    let kind = part.get("type").and_then(Value::as_str).unwrap_or_default();
    let cache_control = part.get("cache_control").and_then(|c| serde_json::from_value::<CacheControl>(c.clone()).ok());
    Ok(match kind {
        "text" => Block::Text {
            text: part.get("text").and_then(Value::as_str).unwrap_or_default().to_string(),
            cache_control,
        },
        "image_url" => {
            let iu = part.get("image_url");
            // `image_url` may be an object `{url, detail}` or, in some clients, a bare string.
            let url = iu
                .and_then(|i| i.get("url").and_then(Value::as_str).or_else(|| i.as_str()))
                .ok_or_else(|| LvError::bad_request("image_url.url is required"))?;
            Block::Image {
                source: MediaSource::from_url(url),
                detail: iu.and_then(|i| i.get("detail")).and_then(Value::as_str).map(String::from),
            }
        }
        "input_audio" => {
            let a = part.get("input_audio").cloned().unwrap_or(Value::Null);
            let format = a.get("format").and_then(Value::as_str).map(String::from);
            Block::Audio {
                source: MediaSource::Base64 {
                    media_type: format!("audio/{}", format.as_deref().unwrap_or("wav")),
                    data: a.get("data").and_then(Value::as_str).unwrap_or_default().to_string(),
                },
                format,
            }
        }
        "file" => {
            let f = part.get("file").cloned().unwrap_or(Value::Null);
            let filename = f.get("filename").and_then(Value::as_str).map(String::from);
            let source = if let Some(id) = f.get("file_id").and_then(Value::as_str) {
                MediaSource::FileId { file_id: id.to_string() }
            } else if let Some(data) = f.get("file_data").and_then(Value::as_str) {
                MediaSource::from_url(data)
            } else {
                return Err(LvError::bad_request("file parts need `file_id` or `file_data`"));
            };
            Block::Document { source, filename }
        }
        _ => Block::Opaque { provider: "openai".into(), raw: part.clone() },
    })
}

fn decode_tools(tools: &Value) -> Result<Vec<ToolDef>, LvError> {
    let Some(tools) = tools.as_array() else {
        return Err(LvError::bad_request("`tools` must be an array").with_param("tools"));
    };
    tools
        .iter()
        .map(|t| {
            let f = t
                .get("function")
                .ok_or_else(|| LvError::bad_request("only `function` tools are supported").with_param("tools"))?;
            Ok(ToolDef {
                name: f
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| LvError::bad_request("tools[].function.name is required").with_param("tools"))?
                    .to_string(),
                description: f.get("description").and_then(Value::as_str).map(String::from),
                parameters: f.get("parameters").cloned().unwrap_or_else(|| json!({"type": "object", "properties": {}})),
                strict: f.get("strict").and_then(Value::as_bool),
            })
        })
        .collect()
}

fn decode_tool_choice(v: &Value) -> Result<ToolChoice, LvError> {
    match v {
        Value::String(s) => match s.as_str() {
            "auto" => Ok(ToolChoice::Auto),
            "none" => Ok(ToolChoice::None),
            "required" | "any" => Ok(ToolChoice::Required),
            other => Err(LvError::bad_request(format!("invalid tool_choice `{other}`")).with_param("tool_choice")),
        },
        Value::Object(o) => o
            .get("function")
            .and_then(|f| f.get("name"))
            .and_then(Value::as_str)
            .map(|n| ToolChoice::Tool(n.to_string()))
            .ok_or_else(|| LvError::bad_request("tool_choice.function.name is required").with_param("tool_choice")),
        _ => Err(LvError::bad_request("invalid tool_choice").with_param("tool_choice")),
    }
}

fn decode_response_format(v: &Value) -> Result<OutputSpec, LvError> {
    match v.get("type").and_then(Value::as_str) {
        Some("text") | None => Ok(OutputSpec::Text),
        Some("json_object") => Ok(OutputSpec::JsonObject),
        Some("json_schema") => {
            let js = v.get("json_schema").ok_or_else(|| {
                LvError::bad_request("response_format.json_schema is required").with_param("response_format")
            })?;
            Ok(OutputSpec::JsonSchema {
                name: js.get("name").and_then(Value::as_str).unwrap_or("response").to_string(),
                schema: js.get("schema").cloned().unwrap_or_else(|| json!({})),
                strict: js.get("strict").and_then(Value::as_bool),
            })
        }
        Some(other) => {
            Err(LvError::bad_request(format!("unsupported response_format `{other}`")).with_param("response_format"))
        }
    }
}

/// Options controlling how [`encode_request`] adapts to a particular OpenAI-compatible provider.
#[derive(Debug, Clone)]
pub struct EncodeOptions<'a> {
    /// Provider id, used to pick `provider_options` and to label passthrough of opaque blocks.
    pub provider: &'a str,
    /// Model name sent upstream.
    pub model: &'a str,
    /// Pass `Conversation::extra_params` through unchanged.
    pub passthrough_extra_params: bool,
    /// Send `max_completion_tokens` instead of `max_tokens`.
    pub use_max_completion_tokens: bool,
    /// Provider accepts `top_k`.
    pub supports_top_k: bool,
}

pub fn encode_request(conv: &Conversation, opts: &EncodeOptions<'_>, report: &mut TransformReport) -> Value {
    let mut messages = Vec::new();
    if !conv.system.is_empty() {
        messages.push(json!({"role": "system", "content": encode_content(&conv.system, opts.provider, report)}));
    }
    for turn in &conv.turns {
        messages.extend(encode_turn(turn, opts.provider, report));
    }

    let mut body = Map::new();
    body.insert("model".into(), opts.model.into());
    body.insert("messages".into(), Value::Array(messages));

    let g = &conv.generation;
    let max_key = if opts.use_max_completion_tokens { "max_completion_tokens" } else { "max_tokens" };
    put(&mut body, max_key, g.max_tokens);
    put(&mut body, "temperature", g.temperature);
    put(&mut body, "top_p", g.top_p);
    if g.top_k.is_some() {
        if opts.supports_top_k {
            put(&mut body, "top_k", g.top_k);
        } else {
            report.drop("top_k");
        }
    }
    if !g.stop.is_empty() {
        body.insert("stop".into(), json!(g.stop));
    }
    put(&mut body, "presence_penalty", g.presence_penalty);
    put(&mut body, "frequency_penalty", g.frequency_penalty);
    put(&mut body, "seed", g.seed);
    put(&mut body, "n", g.n);
    put(&mut body, "logit_bias", g.logit_bias.clone().map(Value::Object));
    put(&mut body, "logprobs", g.logprobs);
    put(&mut body, "top_logprobs", g.top_logprobs);
    put(&mut body, "user", conv.user.clone());
    if !conv.metadata.is_empty() {
        body.insert("metadata".into(), Value::Object(conv.metadata.clone()));
    }

    if !conv.tools.is_empty() {
        let tools: Vec<Value> = conv
            .tools
            .iter()
            .map(|t| {
                let mut f = Map::new();
                f.insert("name".into(), t.name.clone().into());
                put(&mut f, "description", t.description.clone());
                f.insert("parameters".into(), t.parameters.clone());
                put(&mut f, "strict", t.strict);
                json!({"type": "function", "function": f})
            })
            .collect();
        body.insert("tools".into(), Value::Array(tools));
    }
    if let Some(choice) = &conv.tool_choice {
        body.insert("tool_choice".into(), encode_tool_choice(choice));
    }
    put(&mut body, "parallel_tool_calls", conv.parallel_tool_calls);

    match &conv.output {
        OutputSpec::Text => {}
        OutputSpec::JsonObject => {
            body.insert("response_format".into(), json!({"type": "json_object"}));
        }
        OutputSpec::JsonSchema { name, schema, strict } => {
            let mut js = Map::new();
            js.insert("name".into(), name.clone().into());
            js.insert("schema".into(), schema.clone());
            put(&mut js, "strict", *strict);
            body.insert("response_format".into(), json!({"type": "json_schema", "json_schema": js}));
        }
    }

    if let Some(r) = &conv.reasoning {
        match (&r.effort, r.budget_tokens) {
            (Some(effort), _) => {
                body.insert("reasoning_effort".into(), effort.clone().into());
            }
            (None, Some(_)) => report.drop("reasoning.budget_tokens"),
            (None, None) => {}
        }
    }

    if conv.stream {
        body.insert("stream".into(), true.into());
        // Always ask for usage: accounting needs it even if the client did not.
        body.insert("stream_options".into(), json!({"include_usage": true}));
    }

    if opts.passthrough_extra_params {
        for (k, v) in &conv.extra_params {
            body.entry(k.clone()).or_insert_with(|| v.clone());
        }
    } else {
        for k in conv.extra_params.keys() {
            report.drop(k.clone());
        }
    }
    if let Some(po) = conv.provider_options(opts.provider) {
        for (k, v) in po {
            body.insert(k.clone(), v.clone());
        }
    }
    Value::Object(body)
}

fn encode_turn(turn: &Turn, provider: &str, report: &mut TransformReport) -> Vec<Value> {
    let with_name = |mut v: Value| {
        if let Some(name) = &turn.name {
            v["name"] = name.clone().into();
        }
        v
    };
    match turn.role {
        Role::System => {
            vec![with_name(json!({"role": "system", "content": encode_content(&turn.blocks, provider, report)}))]
        }
        Role::User => {
            vec![with_name(json!({"role": "user", "content": encode_content(&turn.blocks, provider, report)}))]
        }
        Role::Assistant => {
            let mut content = Vec::new();
            let mut tool_calls = Vec::new();
            let mut refusal = None;
            for b in &turn.blocks {
                match b {
                    Block::ToolCall { id, name, arguments } => tool_calls.push(json!({
                        "id": id, "type": "function", "function": {"name": name, "arguments": arguments}
                    })),
                    Block::Thinking { .. } => report.drop("thinking_blocks"),
                    Block::Refusal { text } => refusal = Some(text.clone()),
                    other => content.push(other.clone()),
                }
            }
            let mut msg = json!({"role": "assistant"});
            msg["content"] = if content.is_empty() { Value::Null } else { encode_content(&content, provider, report) };
            if !tool_calls.is_empty() {
                msg["tool_calls"] = Value::Array(tool_calls);
            }
            if let Some(r) = refusal {
                msg["refusal"] = r.into();
            }
            vec![with_name(msg)]
        }
        Role::Tool => turn
            .blocks
            .iter()
            .filter_map(|b| match b {
                Block::ToolResult { tool_call_id, content, is_error } => {
                    if *is_error {
                        report.drop("tool_result.is_error");
                    }
                    Some(json!({
                        "role": "tool",
                        "tool_call_id": tool_call_id,
                        "content": encode_content(content, provider, report),
                    }))
                }
                _ => {
                    report.drop("non_tool_result_in_tool_turn");
                    None
                }
            })
            .collect(),
    }
}

/// Encodes blocks as a plain string when they are all uncached text, else as content parts.
fn encode_content(blocks: &[Block], provider: &str, report: &mut TransformReport) -> Value {
    let all_plain_text = blocks.iter().all(|b| matches!(b, Block::Text { cache_control: None, .. }));
    if all_plain_text {
        let text: Vec<&str> = blocks.iter().filter_map(Block::as_text).collect();
        return Value::String(text.join(""));
    }
    let parts: Vec<Value> = blocks.iter().filter_map(|b| encode_part(b, provider, report)).collect();
    Value::Array(parts)
}

fn encode_part(block: &Block, provider: &str, report: &mut TransformReport) -> Option<Value> {
    match block {
        Block::Text { text, cache_control } => {
            let mut p = json!({"type": "text", "text": text});
            if let Some(cc) = cache_control {
                p["cache_control"] = serde_json::to_value(cc).ok()?;
            }
            Some(p)
        }
        Block::Image { source, detail } => match source.to_url() {
            Some(url) => {
                let mut iu = json!({"url": url});
                if let Some(d) = detail {
                    iu["detail"] = d.clone().into();
                }
                Some(json!({"type": "image_url", "image_url": iu}))
            }
            None => {
                report.drop("image.file_id");
                None
            }
        },
        Block::Audio { source: MediaSource::Base64 { data, .. }, format } => Some(json!({
            "type": "input_audio",
            "input_audio": {"data": data, "format": format.clone().unwrap_or_else(|| "wav".into())}
        })),
        Block::Audio { .. } => {
            report.drop("audio.url");
            None
        }
        Block::Document { source, filename } => {
            let mut f = Map::new();
            match source {
                MediaSource::FileId { file_id } => {
                    f.insert("file_id".into(), file_id.clone().into());
                }
                MediaSource::Base64 { .. } => {
                    f.insert("file_data".into(), source.to_url().unwrap_or_default().into());
                }
                MediaSource::Url { .. } => {
                    report.drop("document.url");
                    return None;
                }
            }
            put(&mut f, "filename", filename.clone());
            Some(json!({"type": "file", "file": f}))
        }
        Block::Opaque { provider: p, raw } if p == provider || p == "openai" => Some(raw.clone()),
        Block::Opaque { provider: p, .. } => {
            report.drop(format!("opaque_block.{p}"));
            None
        }
        Block::ToolResult { content, .. } => {
            // Nested tool results are flattened to their text.
            let text: String = content.iter().filter_map(Block::as_text).collect();
            Some(json!({"type": "text", "text": text}))
        }
        Block::Thinking { .. } => {
            report.drop("thinking_blocks");
            None
        }
        Block::Refusal { text } => Some(json!({"type": "text", "text": text})),
        Block::ToolCall { .. } => {
            report.drop("tool_call_in_content");
            None
        }
    }
}

fn encode_tool_choice(choice: &ToolChoice) -> Value {
    match choice {
        ToolChoice::Auto => "auto".into(),
        ToolChoice::None => "none".into(),
        ToolChoice::Required => "required".into(),
        ToolChoice::Tool(name) => json!({"type": "function", "function": {"name": name}}),
    }
}

// ---------------------------------------------------------------------------------------------
// Responses
// ---------------------------------------------------------------------------------------------

pub fn parse_response(body: &Value) -> Result<ModelOutput, LvError> {
    let choices = body
        .get("choices")
        .and_then(Value::as_array)
        .ok_or_else(|| LvError::internal("upstream response has no `choices`"))?;
    let mut out = ModelOutput {
        id: body.get("id").and_then(Value::as_str).unwrap_or_default().to_string(),
        model: body.get("model").and_then(Value::as_str).unwrap_or_default().to_string(),
        created: body.get("created").and_then(Value::as_i64).unwrap_or_default(),
        system_fingerprint: body.get("system_fingerprint").and_then(Value::as_str).map(String::from),
        usage: body.get("usage").map(parse_usage),
        ..Default::default()
    };
    for (i, c) in choices.iter().enumerate() {
        let msg = c.get("message").cloned().unwrap_or(Value::Null);
        let mut blocks = Vec::new();
        if let Some(r) = msg
            .get("reasoning_content")
            .or_else(|| msg.get("reasoning"))
            .and_then(Value::as_str)
            .filter(|r| !r.is_empty())
        {
            blocks.push(Block::Thinking { text: r.to_string(), signature: None, redacted: false });
        }
        match msg.get("content") {
            Some(Value::String(s)) if !s.is_empty() => blocks.push(Block::text(s.clone())),
            Some(Value::Array(parts)) => {
                for p in parts {
                    if let Ok(b) = decode_part(p) {
                        blocks.push(b);
                    }
                }
            }
            _ => {}
        }
        if let Some(r) = msg.get("refusal").and_then(Value::as_str) {
            blocks.push(Block::Refusal { text: r.to_string() });
        }
        if let Some(calls) = msg.get("tool_calls").and_then(Value::as_array) {
            for call in calls {
                let f = call.get("function").cloned().unwrap_or(Value::Null);
                blocks.push(Block::ToolCall {
                    id: call.get("id").and_then(Value::as_str).unwrap_or_default().to_string(),
                    name: f.get("name").and_then(Value::as_str).unwrap_or_default().to_string(),
                    arguments: f.get("arguments").and_then(Value::as_str).unwrap_or("{}").to_string(),
                });
            }
        }
        out.choices.push(Choice {
            index: c.get("index").and_then(Value::as_u64).map(|x| x as u32).unwrap_or(i as u32),
            blocks,
            finish_reason: c.get("finish_reason").and_then(Value::as_str).map(parse_finish_reason),
        });
    }
    for key in ["service_tier", "citations", "search_results"] {
        if let Some(v) = body.get(key) {
            out.provider_fields.insert(key.into(), v.clone());
        }
    }
    Ok(out)
}

pub fn parse_finish_reason(s: &str) -> FinishReason {
    match s {
        "stop" => FinishReason::Stop,
        "length" => FinishReason::Length,
        "tool_calls" | "function_call" => FinishReason::ToolCalls,
        "content_filter" => FinishReason::ContentFilter,
        other => FinishReason::Other(other.to_string()),
    }
}

pub fn parse_usage(u: &Value) -> Usage {
    let n = |v: Option<&Value>| v.and_then(Value::as_u64).unwrap_or(0);
    let prompt = n(u.get("prompt_tokens"));
    let completion = n(u.get("completion_tokens"));
    Usage {
        prompt_tokens: prompt,
        completion_tokens: completion,
        total_tokens: u.get("total_tokens").and_then(Value::as_u64).unwrap_or(prompt + completion),
        cache_read_tokens: n(u.pointer("/prompt_tokens_details/cached_tokens")),
        cache_write_tokens: 0,
        cache_write_1h_tokens: 0,
        reasoning_tokens: n(u.pointer("/completion_tokens_details/reasoning_tokens")),
        estimated: false,
        audio_input_tokens: n(u.pointer("/prompt_tokens_details/audio_tokens")),
        cache_read_audio_tokens: 0,
        image_input_tokens: 0,
        audio_output_tokens: n(u.pointer("/completion_tokens_details/audio_tokens")),
    }
}

pub fn encode_usage(u: &Usage) -> Value {
    json!({
        "prompt_tokens": u.prompt_tokens,
        "completion_tokens": u.completion_tokens,
        "total_tokens": u.total_tokens,
        "prompt_tokens_details": {"cached_tokens": u.cache_read_tokens},
        "completion_tokens_details": {"reasoning_tokens": u.reasoning_tokens},
    })
}

pub fn encode_response(out: &ModelOutput) -> Value {
    let choices: Vec<Value> = out
        .choices
        .iter()
        .map(|c| {
            let mut text = String::new();
            let mut reasoning = String::new();
            let mut tool_calls = Vec::new();
            let mut refusal = None;
            for b in &c.blocks {
                match b {
                    Block::Text { text: t, .. } => text.push_str(t),
                    Block::Thinking { text: t, .. } => reasoning.push_str(t),
                    Block::ToolCall { id, name, arguments } => tool_calls.push(json!({
                        "id": id, "type": "function", "function": {"name": name, "arguments": arguments}
                    })),
                    Block::Refusal { text: t } => refusal = Some(t.clone()),
                    _ => {}
                }
            }
            let mut msg = json!({"role": "assistant", "content": if text.is_empty() && !tool_calls.is_empty() { Value::Null } else { text.into() }});
            if !reasoning.is_empty() {
                msg["reasoning_content"] = reasoning.into();
            }
            if !tool_calls.is_empty() {
                msg["tool_calls"] = Value::Array(tool_calls);
            }
            msg["refusal"] = refusal.map(Value::String).unwrap_or(Value::Null);
            json!({
                "index": c.index,
                "message": msg,
                "finish_reason": c.finish_reason.as_ref().map(|f| f.as_openai().to_string()),
                "logprobs": Value::Null,
            })
        })
        .collect();
    let mut resp = json!({
        "id": out.id,
        "object": "chat.completion",
        "created": out.created,
        "model": out.model,
        "choices": choices,
    });
    if let Some(u) = &out.usage {
        resp["usage"] = encode_usage(u);
    }
    if let Some(fp) = &out.system_fingerprint {
        resp["system_fingerprint"] = fp.clone().into();
    }
    for (k, v) in &out.provider_fields {
        resp[k] = v.clone();
    }
    resp
}

// ---------------------------------------------------------------------------------------------
// Streaming
// ---------------------------------------------------------------------------------------------

/// Parses upstream `chat.completion.chunk` objects into deltas.
#[derive(Debug, Default)]
pub struct ChunkParser {
    started: bool,
    /// (choice, tool index) pairs whose start has been emitted.
    tool_calls_started: std::collections::HashSet<(u32, u32)>,
}

impl ChunkParser {
    pub fn parse(&mut self, chunk: &Value) -> Vec<OutputDelta> {
        let mut deltas = Vec::new();
        if !self.started {
            self.started = true;
            deltas.push(OutputDelta::Start {
                id: chunk.get("id").and_then(Value::as_str).unwrap_or_default().to_string(),
                model: chunk.get("model").and_then(Value::as_str).unwrap_or_default().to_string(),
                created: chunk.get("created").and_then(Value::as_i64).unwrap_or_default(),
            });
        }
        for c in chunk.get("choices").and_then(Value::as_array).into_iter().flatten() {
            let choice = c.get("index").and_then(Value::as_u64).unwrap_or(0) as u32;
            let delta = c.get("delta").cloned().unwrap_or(Value::Null);
            if let Some(r) = delta
                .get("reasoning_content")
                .or_else(|| delta.get("reasoning"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                deltas.push(OutputDelta::Thinking { choice, text: r.to_string() });
            }
            if let Some(t) = delta.get("content").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                deltas.push(OutputDelta::Text { choice, text: t.to_string() });
            }
            if let Some(t) = delta.get("refusal").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                deltas.push(OutputDelta::Refusal { choice, text: t.to_string() });
            }
            for tc in delta.get("tool_calls").and_then(Value::as_array).into_iter().flatten() {
                let index = tc.get("index").and_then(Value::as_u64).unwrap_or(0) as u32;
                let f = tc.get("function").cloned().unwrap_or(Value::Null);
                if self.tool_calls_started.insert((choice, index)) {
                    deltas.push(OutputDelta::ToolCallStart {
                        choice,
                        index,
                        id: tc.get("id").and_then(Value::as_str).unwrap_or_default().to_string(),
                        name: f.get("name").and_then(Value::as_str).unwrap_or_default().to_string(),
                    });
                }
                if let Some(args) = f.get("arguments").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    deltas.push(OutputDelta::ToolCallArguments { choice, index, fragment: args.to_string() });
                }
            }
            if let Some(fr) = c.get("finish_reason").and_then(Value::as_str) {
                deltas.push(OutputDelta::Finish { choice, reason: parse_finish_reason(fr) });
            }
        }
        if let Some(u) = chunk.get("usage").filter(|u| !u.is_null()) {
            deltas.push(OutputDelta::Usage { usage: parse_usage(u) });
        }
        deltas
    }
}

/// Encodes deltas as OpenAI `chat.completion.chunk` objects for clients.
#[derive(Debug, Default)]
pub struct ChunkEncoder {
    id: String,
    model: String,
    created: i64,
    role_sent: std::collections::HashSet<u32>,
    /// Maps (choice, upstream tool index) to the dense index sent to the client.
    tool_index: HashMap<(u32, u32), u32>,
}

impl ChunkEncoder {
    /// Overrides the model name reported in chunks.
    pub fn with_model(model: impl Into<String>) -> Self {
        Self { model: model.into(), ..Default::default() }
    }

    pub fn encode(&mut self, delta: &OutputDelta) -> Option<Value> {
        let (choice, mut d, finish) = match delta {
            OutputDelta::Start { id, model, created } => {
                self.id = id.clone();
                if self.model.is_empty() {
                    self.model = model.clone();
                }
                self.created = *created;
                return None;
            }
            OutputDelta::Usage { usage } => {
                let mut chunk = self.envelope(vec![]);
                chunk["usage"] = encode_usage(usage);
                return Some(chunk);
            }
            OutputDelta::Text { choice, text } => (*choice, json!({"content": text}), None),
            OutputDelta::Thinking { choice, text } => (*choice, json!({"reasoning_content": text}), None),
            OutputDelta::ThinkingSignature { .. } => return None,
            OutputDelta::Refusal { choice, text } => (*choice, json!({"refusal": text}), None),
            OutputDelta::ToolCallStart { choice, index, id, name } => {
                let next = self.tool_index.iter().filter(|((c, _), _)| c == choice).count() as u32;
                let idx = *self.tool_index.entry((*choice, *index)).or_insert(next);
                (
                    *choice,
                    json!({"tool_calls": [{"index": idx, "id": id, "type": "function", "function": {"name": name, "arguments": ""}}]}),
                    None,
                )
            }
            OutputDelta::ToolCallArguments { choice, index, fragment } => {
                let idx = self.tool_index.get(&(*choice, *index)).copied().unwrap_or(0);
                (*choice, json!({"tool_calls": [{"index": idx, "function": {"arguments": fragment}}]}), None)
            }
            OutputDelta::Finish { choice, reason } => (*choice, json!({}), Some(reason.as_openai().to_string())),
        };
        if self.role_sent.insert(choice) {
            d["role"] = "assistant".into();
        }
        Some(
            self.envelope(vec![json!({"index": choice, "delta": d, "finish_reason": finish, "logprobs": Value::Null})]),
        )
    }

    fn envelope(&self, choices: Vec<Value>) -> Value {
        json!({
            "id": self.id,
            "object": "chat.completion.chunk",
            "created": self.created,
            "model": self.model,
            "choices": choices,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts() -> EncodeOptions<'static> {
        EncodeOptions {
            provider: "openai",
            model: "gpt-x",
            passthrough_extra_params: true,
            use_max_completion_tokens: false,
            supports_top_k: false,
        }
    }

    #[test]
    fn decodes_full_request() {
        let conv = decode_request(json!({
            "model": "gpt",
            "messages": [
                {"role": "system", "content": "be nice"},
                {"role": "user", "content": [
                    {"type": "text", "text": "what is this"},
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,QQ==", "detail": "low"}}
                ]},
                {"role": "assistant", "content": null, "tool_calls": [
                    {"id": "c1", "type": "function", "function": {"name": "look", "arguments": "{\"x\":1}"}}
                ]},
                {"role": "tool", "tool_call_id": "c1", "content": "a cat"},
                {"role": "system", "content": "late system"}
            ],
            "max_completion_tokens": 50,
            "stop": "END",
            "tools": [{"type": "function", "function": {"name": "look", "parameters": {"type": "object"}}}],
            "tool_choice": {"type": "function", "function": {"name": "look"}},
            "response_format": {"type": "json_schema", "json_schema": {"name": "r", "schema": {"type": "object"}, "strict": true}},
            "reasoning_effort": "low",
            "stream": true,
            "stream_options": {"include_usage": true},
            "provider_options": {"anthropic": {"top_k": 3}},
            "custom_field": 7
        }))
        .unwrap();
        assert_eq!(conv.system, vec![Block::text("be nice")]);
        assert_eq!(conv.turns.len(), 4);
        assert_eq!(conv.turns[3].role, Role::System);
        assert!(
            matches!(&conv.turns[0].blocks[1], Block::Image { source: MediaSource::Base64 { .. }, detail: Some(d) } if d == "low")
        );
        assert!(matches!(&conv.turns[1].blocks[0], Block::ToolCall { name, .. } if name == "look"));
        assert!(matches!(&conv.turns[2].blocks[0], Block::ToolResult { tool_call_id, .. } if tool_call_id == "c1"));
        assert_eq!(conv.generation.max_tokens, Some(50));
        assert_eq!(conv.generation.stop, vec!["END"]);
        assert_eq!(conv.tool_choice, Some(ToolChoice::Tool("look".into())));
        assert!(matches!(conv.output, OutputSpec::JsonSchema { strict: Some(true), .. }));
        assert_eq!(conv.reasoning.as_ref().unwrap().effort.as_deref(), Some("low"));
        assert!(conv.stream && conv.stream_include_usage);
        assert_eq!(conv.provider_options["anthropic"]["top_k"], 3);
        assert_eq!(conv.extra_params["custom_field"], 7);
        assert!(!conv.extra_params.contains_key("model"));
    }

    #[test]
    fn rejects_invalid_requests() {
        assert!(decode_request(json!({"messages": [{"role": "user", "content": "x"}]})).is_err());
        assert!(decode_request(json!({"model": "m", "messages": []})).is_err());
        let err = decode_request(json!({"model": "m", "messages": [{"role": "wizard", "content": "x"}]})).unwrap_err();
        assert_eq!(err.param.as_deref(), Some("messages[0]"));
        assert!(decode_request(json!({"model": "m", "messages": [{"role": "tool", "content": "x"}]})).is_err());
    }

    #[test]
    fn openai_request_round_trips_through_ir() {
        let original = json!({
            "model": "gpt-x",
            "messages": [
                {"role": "system", "content": "sys"},
                {"role": "user", "content": "hello", "name": "bob"},
                {"role": "assistant", "content": null, "tool_calls": [
                    {"id": "c1", "type": "function", "function": {"name": "f", "arguments": "{}"}}
                ]},
                {"role": "tool", "tool_call_id": "c1", "content": "42"}
            ],
            "max_tokens": 10,
            "temperature": 0.5,
            "tools": [{"type": "function", "function": {"name": "f", "parameters": {"type": "object"}}}],
            "tool_choice": "auto",
            "response_format": {"type": "json_object"},
            "seed": 1,
            "x_vendor_flag": true
        });
        let conv = decode_request(original.clone()).unwrap();
        let mut report = TransformReport::default();
        let encoded = encode_request(&conv, &opts(), &mut report);
        assert!(report.is_empty(), "{report:?}");
        assert_eq!(encoded, original);
    }

    #[test]
    fn encode_reports_what_it_drops() {
        let mut conv = decode_request(json!({
            "model": "m",
            "messages": [
                {"role": "user", "content": "q"},
                {"role": "assistant", "content": "a", "reasoning_content": "thought"}
            ],
            "top_k": 5,
            "vendor_x": 1
        }))
        .unwrap();
        conv.turns[0].blocks.push(Block::Opaque { provider: "anthropic".into(), raw: json!({}) });
        let mut report = TransformReport::default();
        let o = EncodeOptions { passthrough_extra_params: false, ..opts() };
        let body = encode_request(&conv, &o, &mut report);
        assert!(body.get("top_k").is_none());
        assert!(body.get("vendor_x").is_none());
        assert_eq!(report.dropped, vec!["opaque_block.anthropic", "thinking_blocks", "top_k", "vendor_x"]);
    }

    #[test]
    fn streaming_requests_always_ask_for_usage() {
        let conv =
            decode_request(json!({"model": "m", "messages": [{"role": "user", "content": "q"}], "stream": true}))
                .unwrap();
        let body = encode_request(&conv, &opts(), &mut TransformReport::default());
        assert_eq!(body["stream_options"]["include_usage"], true);
    }

    #[test]
    fn provider_options_override_body() {
        let conv = decode_request(json!({
            "model": "m", "messages": [{"role": "user", "content": "q"}],
            "temperature": 1.0,
            "provider_options": {"openai": {"temperature": 0.1, "service_tier": "flex"}, "other": {"x": 1}}
        }))
        .unwrap();
        let body = encode_request(&conv, &opts(), &mut TransformReport::default());
        assert_eq!(body["temperature"], 0.1);
        assert_eq!(body["service_tier"], "flex");
        assert!(body.get("x").is_none());
    }

    #[test]
    fn parses_and_reencodes_response() {
        let upstream = json!({
            "id": "chatcmpl-1", "object": "chat.completion", "created": 10, "model": "gpt-x",
            "choices": [{"index": 0, "finish_reason": "tool_calls", "message": {
                "role": "assistant", "content": null, "reasoning_content": "hmm",
                "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "f", "arguments": "{\"a\":1}"}}]
            }}],
            "usage": {"prompt_tokens": 7, "completion_tokens": 3, "total_tokens": 10,
                      "prompt_tokens_details": {"cached_tokens": 2}, "completion_tokens_details": {"reasoning_tokens": 1}}
        });
        let out = parse_response(&upstream).unwrap();
        assert_eq!(out.choices[0].finish_reason, Some(FinishReason::ToolCalls));
        assert_eq!(out.choices[0].blocks.len(), 2);
        let u = out.usage.unwrap();
        assert_eq!((u.prompt_tokens, u.completion_tokens, u.cache_read_tokens, u.reasoning_tokens), (7, 3, 2, 1));
        let enc = encode_response(&out);
        assert_eq!(enc["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"], "{\"a\":1}");
        assert_eq!(enc["choices"][0]["message"]["reasoning_content"], "hmm");
        assert_eq!(enc["choices"][0]["message"]["content"], Value::Null);
        assert_eq!(enc["usage"]["total_tokens"], 10);
    }

    #[test]
    fn chunk_parser_and_encoder_round_trip() {
        let chunks = [
            json!({"id": "x", "model": "m", "created": 1, "choices": [{"index": 0, "delta": {"role": "assistant", "content": ""}}]}),
            json!({"id": "x", "model": "m", "created": 1, "choices": [{"index": 0, "delta": {"content": "Hel"}}]}),
            json!({"id": "x", "model": "m", "created": 1, "choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "id": "c1", "function": {"name": "f", "arguments": ""}}]}}]}),
            json!({"id": "x", "model": "m", "created": 1, "choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "function": {"arguments": "{}"}}]}}]}),
            json!({"id": "x", "model": "m", "created": 1, "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]}),
            json!({"id": "x", "model": "m", "created": 1, "choices": [], "usage": {"prompt_tokens": 1, "completion_tokens": 2, "total_tokens": 3}}),
        ];
        let mut parser = ChunkParser::default();
        let deltas: Vec<OutputDelta> = chunks.iter().flat_map(|c| parser.parse(c)).collect();
        assert_eq!(
            deltas,
            vec![
                OutputDelta::Start { id: "x".into(), model: "m".into(), created: 1 },
                OutputDelta::Text { choice: 0, text: "Hel".into() },
                OutputDelta::ToolCallStart { choice: 0, index: 0, id: "c1".into(), name: "f".into() },
                OutputDelta::ToolCallArguments { choice: 0, index: 0, fragment: "{}".into() },
                OutputDelta::Finish { choice: 0, reason: FinishReason::ToolCalls },
                OutputDelta::Usage { usage: Usage::new(1, 2) },
            ]
        );
        let mut enc = ChunkEncoder::default();
        let out: Vec<Value> = deltas.iter().filter_map(|d| enc.encode(d)).collect();
        assert_eq!(out.len(), 5);
        assert_eq!(out[0]["choices"][0]["delta"]["role"], "assistant");
        assert_eq!(out[0]["choices"][0]["delta"]["content"], "Hel");
        assert_eq!(out[0]["id"], "x");
        assert_eq!(out[1]["choices"][0]["delta"]["tool_calls"][0]["function"]["name"], "f");
        assert!(out[2]["choices"][0]["delta"].get("role").is_none());
        assert_eq!(out[3]["choices"][0]["finish_reason"], "tool_calls");
        assert_eq!(out[4]["usage"]["total_tokens"], 3);
    }
}
