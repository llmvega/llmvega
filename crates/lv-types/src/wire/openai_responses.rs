//! OpenAI Responses API as an ingress format, for providers without a native Responses API.
//!
//! The bridge itself is stateless. Built-in tools need a deployment that serves the Responses API
//! natively. `previous_response_id` is resolved before this point when the gateway stores responses;
//! otherwise it needs a native deployment too. Both are rejected here with a clear error.

use serde_json::{Value, json};

use crate::{
    Block, Conversation, FinishReason, GenerationParams, LvError, MediaSource, ModelOutput, OutputDelta, OutputSpec,
    ReasoningSpec, Role, ToolChoice, ToolDef, Turn, Usage,
};

fn decode_part(p: &Value) -> Result<Block, LvError> {
    Ok(match p.get("type").and_then(Value::as_str) {
        Some("input_text") | Some("output_text") | Some("text") => Block::text(p["text"].as_str().unwrap_or_default()),
        Some("refusal") => Block::Refusal { text: p["refusal"].as_str().unwrap_or_default().to_string() },
        Some("input_image") => {
            let source = match (p.get("image_url").and_then(Value::as_str), p.get("file_id").and_then(Value::as_str)) {
                (Some(url), _) => MediaSource::from_url(url),
                (None, Some(id)) => MediaSource::FileId { file_id: id.to_string() },
                _ => return Err(LvError::bad_request("input_image needs image_url or file_id")),
            };
            Block::Image { source, detail: p.get("detail").and_then(Value::as_str).map(String::from) }
        }
        Some("input_file") => {
            let source = match (p.get("file_data").and_then(Value::as_str), p.get("file_id").and_then(Value::as_str)) {
                (Some(data), _) => MediaSource::from_url(data),
                (None, Some(id)) => MediaSource::FileId { file_id: id.to_string() },
                _ => match p.get("file_url").and_then(Value::as_str) {
                    Some(url) => MediaSource::Url { url: url.to_string() },
                    None => return Err(LvError::bad_request("input_file needs file_data, file_id or file_url")),
                },
            };
            Block::Document { source, filename: p.get("filename").and_then(Value::as_str).map(String::from) }
        }
        _ => Block::Opaque { provider: "openai".into(), raw: p.clone() },
    })
}

fn decode_content(c: Option<&Value>) -> Result<Vec<Block>, LvError> {
    match c {
        None | Some(Value::Null) => Ok(vec![]),
        Some(Value::String(s)) => Ok(vec![Block::text(s.clone())]),
        Some(Value::Array(parts)) => parts.iter().map(decode_part).collect(),
        Some(_) => Err(LvError::bad_request("content must be a string or an array of parts")),
    }
}

/// Appends blocks to the last turn when it has the same role, else starts a new turn.
fn push(conv: &mut Conversation, role: Role, blocks: Vec<Block>) {
    match conv.turns.last_mut() {
        Some(t) if t.role == role && role != Role::System => t.blocks.extend(blocks),
        _ => conv.turns.push(Turn::new(role, blocks)),
    }
}

pub fn decode_request(body: Value) -> Result<Conversation, LvError> {
    let Value::Object(obj) = body else {
        return Err(LvError::bad_request("request body must be a JSON object"));
    };
    let model = obj
        .get("model")
        .and_then(Value::as_str)
        .filter(|m| !m.is_empty())
        .ok_or_else(|| LvError::bad_request("`model` is required").with_param("model"))?;
    if obj.get("previous_response_id").is_some_and(|v| !v.is_null()) {
        return Err(LvError::bad_request(
            "`previous_response_id` needs stored responses (`responses: {store: true}`) or a deployment with native Responses API support; send the full conversation in `input` instead",
        )
        .with_param("previous_response_id"));
    }
    let mut conv = Conversation { model: model.to_string(), ..Default::default() };
    if let Some(i) = obj.get("instructions").and_then(Value::as_str) {
        conv.system.push(Block::text(i));
    }
    match obj.get("input") {
        Some(Value::String(s)) => conv.turns.push(Turn::user_text(s.clone())),
        Some(Value::Array(items)) => {
            for (n, item) in items.iter().enumerate() {
                let at = |e: LvError| e.with_param(format!("input[{n}]"));
                match item.get("type").and_then(Value::as_str) {
                    Some("function_call") => push(
                        &mut conv,
                        Role::Assistant,
                        vec![Block::ToolCall {
                            id: item["call_id"].as_str().unwrap_or_default().to_string(),
                            name: item["name"].as_str().unwrap_or_default().to_string(),
                            arguments: item["arguments"].as_str().unwrap_or("{}").to_string(),
                        }],
                    ),
                    Some("function_call_output") => {
                        let output = match &item["output"] {
                            Value::String(s) => vec![Block::text(s.clone())],
                            other => decode_content(Some(other)).map_err(at)?,
                        };
                        push(
                            &mut conv,
                            Role::Tool,
                            vec![Block::ToolResult {
                                tool_call_id: item["call_id"].as_str().unwrap_or_default().to_string(),
                                content: output,
                                is_error: false,
                            }],
                        );
                    }
                    Some("reasoning") => {} // encrypted reasoning only round-trips to the same provider
                    Some("message") | None => {
                        let blocks = decode_content(item.get("content")).map_err(at)?;
                        let role = match item.get("role").and_then(Value::as_str) {
                            Some("user") => Role::User,
                            Some("assistant") => Role::Assistant,
                            Some("system") | Some("developer") => {
                                if conv.turns.is_empty() {
                                    conv.system.extend(blocks);
                                    continue;
                                }
                                Role::System
                            }
                            other => return Err(at(LvError::bad_request(format!("unsupported role {other:?}")))),
                        };
                        push(&mut conv, role, blocks);
                    }
                    Some(other) => {
                        return Err(at(LvError::bad_request(format!(
                            "input item type `{other}` needs a deployment with native Responses API support"
                        ))));
                    }
                }
            }
        }
        _ => return Err(LvError::bad_request("`input` must be a string or an array of items").with_param("input")),
    }
    if conv.turns.is_empty() {
        return Err(LvError::bad_request("`input` must contain at least one message").with_param("input"));
    }

    conv.generation = GenerationParams {
        max_tokens: obj.get("max_output_tokens").and_then(Value::as_u64).map(|v| v as u32),
        temperature: obj.get("temperature").and_then(Value::as_f64),
        top_p: obj.get("top_p").and_then(Value::as_f64),
        top_logprobs: obj.get("top_logprobs").and_then(Value::as_u64).map(|v| v as u32),
        ..Default::default()
    };
    conv.stream = obj.get("stream").and_then(Value::as_bool).unwrap_or(false);
    conv.stream_include_usage = true;
    conv.user = obj.get("user").and_then(Value::as_str).map(String::from);
    conv.metadata = obj.get("metadata").and_then(Value::as_object).cloned().unwrap_or_default();
    conv.parallel_tool_calls = obj.get("parallel_tool_calls").and_then(Value::as_bool);
    for t in obj.get("tools").and_then(Value::as_array).into_iter().flatten() {
        match t.get("type").and_then(Value::as_str) {
            Some("function") => conv.tools.push(ToolDef {
                name: t["name"].as_str().unwrap_or_default().to_string(),
                description: t.get("description").and_then(Value::as_str).map(String::from),
                parameters: t.get("parameters").cloned().unwrap_or_else(|| json!({"type": "object", "properties": {}})),
                strict: t.get("strict").and_then(Value::as_bool),
            }),
            other => {
                return Err(LvError::bad_request(format!(
                    "built-in tool {other:?} needs a deployment with native Responses API support"
                ))
                .with_param("tools"));
            }
        }
    }
    if let Some(tc) = obj.get("tool_choice") {
        conv.tool_choice = Some(match tc {
            Value::String(s) if s == "auto" => ToolChoice::Auto,
            Value::String(s) if s == "none" => ToolChoice::None,
            Value::String(s) if s == "required" => ToolChoice::Required,
            Value::Object(o) if o.get("type").and_then(Value::as_str) == Some("function") => {
                ToolChoice::Tool(o.get("name").and_then(Value::as_str).unwrap_or_default().to_string())
            }
            _ => return Err(LvError::bad_request("unsupported tool_choice").with_param("tool_choice")),
        });
    }
    if let Some(f) = obj.get("text").and_then(|t| t.get("format")) {
        conv.output = match f.get("type").and_then(Value::as_str) {
            Some("json_object") => OutputSpec::JsonObject,
            Some("json_schema") => OutputSpec::JsonSchema {
                name: f.get("name").and_then(Value::as_str).unwrap_or("response").to_string(),
                schema: f.get("schema").cloned().unwrap_or_else(|| json!({})),
                strict: f.get("strict").and_then(Value::as_bool),
            },
            _ => OutputSpec::Text,
        };
    }
    if let Some(e) = obj.get("reasoning").and_then(|r| r.get("effort")).and_then(Value::as_str) {
        conv.reasoning = Some(ReasoningSpec { effort: Some(e.to_string()), budget_tokens: None });
    }
    const KNOWN: &[&str] = &[
        "model",
        "input",
        "instructions",
        "max_output_tokens",
        "temperature",
        "top_p",
        "top_logprobs",
        "stream",
        "user",
        "metadata",
        "parallel_tool_calls",
        "tools",
        "tool_choice",
        "text",
        "reasoning",
        "store",
        "previous_response_id",
        "include",
        "truncation",
        "service_tier",
        "background",
        "prompt_cache_key",
    ];
    conv.extra_params = obj.into_iter().filter(|(k, _)| !KNOWN.contains(&k.as_str())).collect();
    Ok(conv)
}

pub fn encode_usage(u: &Usage) -> Value {
    json!({
        "input_tokens": u.prompt_tokens,
        "input_tokens_details": {"cached_tokens": u.cache_read_tokens},
        "output_tokens": u.completion_tokens,
        "output_tokens_details": {"reasoning_tokens": u.reasoning_tokens},
        "total_tokens": u.total_tokens,
    })
}

fn envelope(
    id: &str,
    model: &str,
    created_at: i64,
    status: &str,
    output: Vec<Value>,
    usage: Option<&Usage>,
    finish: Option<&FinishReason>,
) -> Value {
    let incomplete = matches!(finish, Some(FinishReason::Length));
    json!({
        "id": id,
        "object": "response",
        "created_at": created_at,
        "status": if status == "completed" && incomplete { "incomplete" } else { status },
        "incomplete_details": if incomplete { json!({"reason": "max_output_tokens"}) } else { Value::Null },
        "error": Value::Null,
        "model": model,
        "output": output,
        "parallel_tool_calls": true,
        "tool_choice": "auto",
        "tools": [],
        "usage": usage.map(encode_usage),
        "metadata": {},
    })
}

fn response_id(id: &str) -> String {
    if id.starts_with("resp_") { id.to_string() } else { format!("resp_{}", id.trim_start_matches("chatcmpl-")) }
}

fn message_item(id: &str, text: &str, status: &str) -> Value {
    json!({"type": "message", "id": id, "role": "assistant", "status": status,
           "content": [{"type": "output_text", "text": text, "annotations": []}]})
}

fn call_item(id: &str, call_id: &str, name: &str, arguments: &str, status: &str) -> Value {
    json!({"type": "function_call", "id": id, "call_id": call_id, "name": name, "arguments": arguments, "status": status})
}

pub fn encode_response(out: &ModelOutput) -> Value {
    let id = response_id(&out.id);
    let mut output = Vec::new();
    if let Some(c) = out.choices.first() {
        let reasoning: String = c
            .blocks
            .iter()
            .filter_map(
                |b| if let Block::Thinking { text, redacted: false, .. } = b { Some(text.as_str()) } else { None },
            )
            .collect();
        if !reasoning.is_empty() {
            output.push(json!({"type": "reasoning", "id": format!("rs_{id}"), "summary": [{"type": "summary_text", "text": reasoning}]}));
        }
        let text: String = c.blocks.iter().filter_map(Block::as_text).collect();
        if !text.is_empty() {
            output.push(message_item(&format!("msg_{id}"), &text, "completed"));
        }
        for (i, b) in c.blocks.iter().enumerate() {
            if let Block::ToolCall { id: call_id, name, arguments } = b {
                output.push(call_item(&format!("fc_{id}_{i}"), call_id, name, arguments, "completed"));
            }
        }
    }
    let finish = out.choices.first().and_then(|c| c.finish_reason.as_ref());
    envelope(&id, &out.model, out.created, "completed", output, out.usage.as_ref(), finish)
}

/// Asked of the model when a provider has no compaction of its own.
const COMPACTION_PROMPT: &str = "Write a summary of the conversation above that could replace it. Keep every fact, decision, name, number, file path and open question the conversation would need in order to continue, and the user's goals and preferences. Leave out pleasantries. Reply with the summary only.";

/// The request that compacts `items` on a provider with no compaction of its own.
pub fn compaction_request(model: &str, items: &[Value], instructions: Option<&str>) -> Result<Conversation, LvError> {
    let mut input = items.to_vec();
    input.push(json!({"type": "message", "role": "user", "content": COMPACTION_PROMPT}));
    decode_request(json!({"model": model, "input": input, "instructions": instructions}))
}

/// What `/v1/responses/compact` answers on such a provider. A plain message rather than OpenAI's
/// opaque `compaction` item, so it can be sent back as input to any provider.
pub fn encode_compaction(out: &ModelOutput) -> Value {
    let id = response_id(&out.id);
    let summary = out.text();
    json!({
        "id": id,
        "object": "response.compaction",
        "created_at": out.created,
        "output": [{
            "type": "message",
            "id": format!("msg_{id}"),
            "role": "user",
            "status": "completed",
            "content": [{"type": "input_text", "text": format!("Summary of the conversation so far:\n\n{summary}")}],
        }],
        "usage": out.usage.as_ref().map(encode_usage),
    })
}

/// A stored response as the events a live one would have sent, ending the same way. Text arrives as
/// one delta, because the original chunks were not kept.
pub fn replay_events(response: &Value) -> Vec<(String, Value)> {
    let mut events: Vec<(String, Value)> = Vec::new();
    let mut emit = |name: &str, mut data: Value| {
        data["type"] = json!(name);
        data["sequence_number"] = json!(events.len());
        events.push((name.to_string(), data));
    };
    let mut pending = response.clone();
    pending["status"] = json!("in_progress");
    pending["output"] = json!([]);
    pending["usage"] = Value::Null;
    emit("response.created", json!({"response": pending}));
    emit("response.in_progress", json!({"response": pending}));
    for (output_index, item) in response["output"].as_array().map_or(&[][..], Vec::as_slice).iter().enumerate() {
        let item_id = item["id"].clone();
        let kind = item["type"].as_str().unwrap_or_default();
        let mut opening = item.clone();
        opening["status"] = json!("in_progress");
        match kind {
            "message" => opening["content"] = json!([]),
            "function_call" => opening["arguments"] = json!(""),
            _ => {}
        }
        emit("response.output_item.added", json!({"output_index": output_index, "item": opening}));
        if kind == "message" {
            for (content_index, part) in item["content"].as_array().map_or(&[][..], Vec::as_slice).iter().enumerate() {
                let at = json!({"item_id": item_id, "output_index": output_index, "content_index": content_index});
                let with = |extra: Value| {
                    let mut merged = at.clone();
                    merged.as_object_mut().unwrap().extend(extra.as_object().cloned().unwrap_or_default());
                    merged
                };
                let mut empty = part.clone();
                if empty.get("text").is_some() {
                    empty["text"] = json!("");
                }
                emit("response.content_part.added", with(json!({"part": empty})));
                if let Some(text) = part["text"].as_str() {
                    emit("response.output_text.delta", with(json!({"delta": text})));
                    emit("response.output_text.done", with(json!({"text": text})));
                }
                emit("response.content_part.done", with(json!({"part": part})));
            }
        } else if kind == "function_call" {
            let at = json!({"item_id": item_id, "output_index": output_index, "delta": item["arguments"]});
            emit("response.function_call_arguments.delta", at);
            emit(
                "response.function_call_arguments.done",
                json!({"item_id": item_id, "output_index": output_index, "arguments": item["arguments"]}),
            );
        }
        emit("response.output_item.done", json!({"output_index": output_index, "item": item}));
    }
    let end = match response["status"].as_str() {
        Some("failed") => "response.failed",
        Some("incomplete") => "response.incomplete",
        _ => "response.completed",
    };
    emit(end, json!({"response": response}));
    events
}

enum Open {
    Text { item: String, index: usize, text: String },
    Call { item: String, index: usize, call_id: String, name: String, args: String },
}

/// Turns IR deltas into Responses API stream events (`(event, data)` pairs).
#[derive(Default)]
pub struct EventEncoder {
    id: String,
    model: String,
    created: i64,
    seq: u64,
    output: Vec<Value>,
    open: Option<Open>,
    finish: Option<FinishReason>,
    usage: Option<Usage>,
}

impl EventEncoder {
    fn ev(&mut self, name: &str, mut data: Value) -> (String, Value) {
        data["type"] = name.into();
        data["sequence_number"] = self.seq.into();
        self.seq += 1;
        (name.to_string(), data)
    }

    fn close(&mut self, out: &mut Vec<(String, Value)>) {
        match self.open.take() {
            Some(Open::Text { item, index, text }) => {
                let done = message_item(&item, &text, "completed");
                out.push(self.ev(
                    "response.output_text.done",
                    json!({"item_id": item, "output_index": index, "content_index": 0, "text": text}),
                ));
                out.push(self.ev("response.content_part.done", json!({"item_id": item, "output_index": index, "content_index": 0, "part": {"type": "output_text", "text": text, "annotations": []}})));
                out.push(self.ev("response.output_item.done", json!({"output_index": index, "item": done})));
                self.output.push(done);
            }
            Some(Open::Call { item, index, call_id, name, args }) => {
                let done = call_item(&item, &call_id, &name, &args, "completed");
                out.push(self.ev(
                    "response.function_call_arguments.done",
                    json!({"item_id": item, "output_index": index, "arguments": args}),
                ));
                out.push(self.ev("response.output_item.done", json!({"output_index": index, "item": done})));
                self.output.push(done);
            }
            None => {}
        }
    }

    pub fn encode(&mut self, delta: &OutputDelta) -> Vec<(String, Value)> {
        let mut out = Vec::new();
        match delta {
            OutputDelta::Start { id, model, created } => {
                self.id = response_id(id);
                self.model = model.clone();
                self.created = *created;
                let r = envelope(&self.id, &self.model, self.created, "in_progress", vec![], None, None);
                out.push(self.ev("response.created", json!({"response": r.clone()})));
                out.push(self.ev("response.in_progress", json!({"response": r})));
            }
            OutputDelta::Text { choice: 0, text } => {
                if !matches!(self.open, Some(Open::Text { .. })) {
                    self.close(&mut out);
                    let index = self.output.len();
                    let item = format!("msg_{}_{index}", self.id);
                    out.push(self.ev("response.output_item.added", json!({"output_index": index, "item": {"type": "message", "id": item, "role": "assistant", "status": "in_progress", "content": []}})));
                    out.push(self.ev("response.content_part.added", json!({"item_id": item, "output_index": index, "content_index": 0, "part": {"type": "output_text", "text": "", "annotations": []}})));
                    self.open = Some(Open::Text { item, index, text: String::new() });
                }
                if let Some(Open::Text { item, index, text: acc }) = &mut self.open {
                    acc.push_str(text);
                    let (item, index) = (item.clone(), *index);
                    out.push(self.ev(
                        "response.output_text.delta",
                        json!({"item_id": item, "output_index": index, "content_index": 0, "delta": text}),
                    ));
                }
            }
            OutputDelta::ToolCallStart { choice: 0, id, name, .. } => {
                self.close(&mut out);
                let index = self.output.len();
                let item = format!("fc_{}_{index}", self.id);
                out.push(self.ev(
                    "response.output_item.added",
                    json!({"output_index": index, "item": call_item(&item, id, name, "", "in_progress")}),
                ));
                self.open =
                    Some(Open::Call { item, index, call_id: id.clone(), name: name.clone(), args: String::new() });
            }
            OutputDelta::ToolCallArguments { choice: 0, fragment, .. } => {
                if let Some(Open::Call { item, index, args, .. }) = &mut self.open {
                    args.push_str(fragment);
                    let (item, index) = (item.clone(), *index);
                    out.push(self.ev(
                        "response.function_call_arguments.delta",
                        json!({"item_id": item, "output_index": index, "delta": fragment}),
                    ));
                }
            }
            OutputDelta::Finish { choice: 0, reason } => self.finish = Some(reason.clone()),
            OutputDelta::Usage { usage } => self.usage = Some(*usage),
            _ => {}
        }
        out
    }

    pub fn finish(&mut self) -> Vec<(String, Value)> {
        let mut out = Vec::new();
        self.close(&mut out);
        let r = envelope(
            &self.id,
            &self.model,
            self.created,
            "completed",
            self.output.clone(),
            self.usage.as_ref(),
            self.finish.as_ref(),
        );
        let name = if r["status"] == "incomplete" { "response.incomplete" } else { "response.completed" };
        out.push(self.ev(name, json!({"response": r})));
        out
    }

    /// A terminal `response.failed` event for mid-stream errors.
    pub fn fail(&mut self, e: &LvError) -> (String, Value) {
        let mut r = envelope(&self.id, &self.model, self.created, "failed", self.output.clone(), None, None);
        r["error"] = json!({"code": e.kind.code(), "message": e.message});
        self.ev("response.failed", json!({"response": r}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Choice;

    #[test]
    fn replayed_events_end_where_the_response_did() {
        let response = json!({"id": "resp_1", "status": "completed", "usage": {"total_tokens": 3}, "output": [
            {"type": "message", "id": "m", "role": "assistant", "status": "completed",
             "content": [{"type": "output_text", "text": "hi", "annotations": []}]},
            {"type": "function_call", "id": "f", "call_id": "c", "name": "n", "arguments": "{}", "status": "completed"},
        ]});
        let events = replay_events(&response);
        let names: Vec<&str> = events.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names.first(), Some(&"response.created"));
        assert_eq!(names.last(), Some(&"response.completed"));
        assert!(names.contains(&"response.function_call_arguments.done"));
        let delta = events.iter().find(|(n, _)| n == "response.output_text.delta").unwrap();
        assert_eq!(delta.1["delta"], "hi");
        assert_eq!(events.last().unwrap().1["response"], response);
        for (i, (name, data)) in events.iter().enumerate() {
            assert_eq!(data["sequence_number"], i);
            assert_eq!(data["type"], name.as_str());
        }
        assert_eq!(events[0].1["response"]["output"], json!([]), "nothing is produced yet at the start");
        let failed = replay_events(&json!({"status": "failed", "output": []}));
        assert_eq!(failed.last().unwrap().0, "response.failed");
    }

    #[test]
    fn decodes_input_items() {
        let conv = decode_request(json!({
            "model": "m", "instructions": "be brief", "max_output_tokens": 30,
            "input": [
                {"role": "user", "content": [{"type": "input_text", "text": "weather?"}, {"type": "input_image", "image_url": "data:image/png;base64,QQ=="}]},
                {"type": "function_call", "call_id": "c1", "name": "get_weather", "arguments": "{\"city\":\"Paris\"}"},
                {"type": "function_call_output", "call_id": "c1", "output": "20C"},
                {"role": "user", "content": "thanks"}
            ],
            "tools": [{"type": "function", "name": "get_weather", "parameters": {"type": "object"}}],
            "tool_choice": {"type": "function", "name": "get_weather"},
            "text": {"format": {"type": "json_schema", "name": "r", "schema": {"type": "object"}, "strict": true}},
            "reasoning": {"effort": "low"}, "stream": true, "store": false
        }))
        .unwrap();
        assert_eq!(conv.system, vec![Block::text("be brief")]);
        let roles: Vec<Role> = conv.turns.iter().map(|t| t.role).collect();
        assert_eq!(roles, vec![Role::User, Role::Assistant, Role::Tool, Role::User]);
        assert!(matches!(&conv.turns[0].blocks[1], Block::Image { .. }));
        assert!(matches!(&conv.turns[2].blocks[0], Block::ToolResult { tool_call_id, .. } if tool_call_id == "c1"));
        assert_eq!(conv.tool_choice, Some(ToolChoice::Tool("get_weather".into())));
        assert!(matches!(conv.output, OutputSpec::JsonSchema { strict: Some(true), .. }));
        assert_eq!(conv.generation.max_tokens, Some(30));
        assert!(conv.stream && conv.extra_params.is_empty());
    }

    #[test]
    fn stateful_and_builtin_features_are_rejected_with_guidance() {
        let e = decode_request(json!({"model": "m", "input": "x", "previous_response_id": "resp_1"})).unwrap_err();
        assert!(e.message.contains("native Responses API"));
        let e = decode_request(json!({"model": "m", "input": "x", "tools": [{"type": "web_search"}]})).unwrap_err();
        assert!(e.message.contains("web_search"));
        assert!(decode_request(json!({"model": "m", "input": []})).is_err());
    }

    #[test]
    fn encodes_response_with_message_and_calls() {
        let out = ModelOutput {
            id: "chatcmpl-abc".into(),
            model: "m".into(),
            created: 5,
            choices: vec![Choice {
                index: 0,
                blocks: vec![
                    Block::text("hi"),
                    Block::ToolCall { id: "c1".into(), name: "f".into(), arguments: "{}".into() },
                ],
                finish_reason: Some(FinishReason::ToolCalls),
            }],
            usage: Some(Usage::new(3, 2)),
            ..Default::default()
        };
        let r = encode_response(&out);
        assert_eq!(r["id"], "resp_abc");
        assert_eq!(r["status"], "completed");
        assert_eq!(r["output"][0]["content"][0]["text"], "hi");
        assert_eq!(r["output"][1]["type"], "function_call");
        assert_eq!(r["output"][1]["call_id"], "c1");
        assert_eq!(r["usage"]["total_tokens"], 5);
        let mut truncated = out.clone();
        truncated.choices[0].finish_reason = Some(FinishReason::Length);
        assert_eq!(encode_response(&truncated)["status"], "incomplete");
    }

    #[test]
    fn stream_events_are_ordered_and_numbered() {
        let mut e = EventEncoder::default();
        let mut evs = Vec::new();
        for d in [
            OutputDelta::Start { id: "x".into(), model: "m".into(), created: 1 },
            OutputDelta::Text { choice: 0, text: "He".into() },
            OutputDelta::Text { choice: 0, text: "y".into() },
            OutputDelta::ToolCallStart { choice: 0, index: 0, id: "c1".into(), name: "f".into() },
            OutputDelta::ToolCallArguments { choice: 0, index: 0, fragment: "{}".into() },
            OutputDelta::Finish { choice: 0, reason: FinishReason::ToolCalls },
            OutputDelta::Usage { usage: Usage::new(1, 2) },
        ] {
            evs.extend(e.encode(&d));
        }
        evs.extend(e.finish());
        let names: Vec<&str> = evs.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "response.created",
                "response.in_progress",
                "response.output_item.added",
                "response.content_part.added",
                "response.output_text.delta",
                "response.output_text.delta",
                "response.output_text.done",
                "response.content_part.done",
                "response.output_item.done",
                "response.output_item.added",
                "response.function_call_arguments.delta",
                "response.function_call_arguments.done",
                "response.output_item.done",
                "response.completed"
            ]
        );
        assert!(evs.iter().enumerate().all(|(i, (_, d))| d["sequence_number"] == i as u64));
        let done = &evs.last().unwrap().1["response"];
        assert_eq!(done["output"][0]["content"][0]["text"], "Hey");
        assert_eq!(done["output"][1]["arguments"], "{}");
        assert_eq!(done["usage"]["output_tokens"], 2);
    }
}
