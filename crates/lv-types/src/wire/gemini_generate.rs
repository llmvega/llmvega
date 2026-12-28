//! Gemini `generateContent` as an ingress format (`/v1beta/models/{model}:generateContent` and
//! `:streamGenerateContent`), so Google GenAI SDK clients can call any model behind the gateway.

use serde_json::{Value, json};

use crate::{
    Block, Conversation, ErrorKind, FinishReason, GenerationParams, LvError, MediaSource, ModelOutput, OutputDelta,
    OutputSpec, ReasoningSpec, Role, ToolChoice, ToolDef, Turn, Usage,
};

fn media(mime: &str, source: MediaSource) -> Block {
    if mime.starts_with("image/") {
        Block::Image { source, detail: None }
    } else if mime.starts_with("audio/") {
        Block::Audio { source, format: mime.strip_prefix("audio/").map(String::from) }
    } else {
        Block::Document { source, filename: None }
    }
}

fn decode_parts(parts: &[Value]) -> (Vec<Block>, Vec<Block>) {
    // Returns (regular blocks, tool results); tool results go in their own turn.
    let mut blocks = Vec::new();
    let mut results = Vec::new();
    for p in parts {
        if let Some(t) = p.get("text").and_then(Value::as_str) {
            if p.get("thought").and_then(Value::as_bool) == Some(true) {
                blocks.push(Block::Thinking {
                    text: t.to_string(),
                    signature: p.get("thoughtSignature").and_then(Value::as_str).map(String::from),
                    redacted: false,
                });
            } else {
                blocks.push(Block::text(t));
            }
        } else if let Some(d) = p.get("inlineData") {
            let mime = d["mimeType"].as_str().unwrap_or("application/octet-stream");
            blocks.push(media(
                mime,
                MediaSource::Base64 { media_type: mime.into(), data: d["data"].as_str().unwrap_or_default().into() },
            ));
        } else if let Some(f) = p.get("fileData") {
            let mime = f["mimeType"].as_str().unwrap_or("application/octet-stream");
            blocks.push(media(mime, MediaSource::Url { url: f["fileUri"].as_str().unwrap_or_default().into() }));
        } else if let Some(fc) = p.get("functionCall") {
            let name = fc["name"].as_str().unwrap_or_default().to_string();
            blocks.push(Block::ToolCall {
                id: fc.get("id").and_then(Value::as_str).map(String::from).unwrap_or_else(|| name.clone()),
                name,
                arguments: fc.get("args").map(Value::to_string).unwrap_or_else(|| "{}".into()),
            });
        } else if let Some(fr) = p.get("functionResponse") {
            let name = fr["name"].as_str().unwrap_or_default().to_string();
            results.push(Block::ToolResult {
                tool_call_id: fr.get("id").and_then(Value::as_str).map(String::from).unwrap_or(name),
                content: vec![Block::text(fr.get("response").map(Value::to_string).unwrap_or_default())],
                is_error: fr.pointer("/response/error").is_some(),
            });
        } else {
            blocks.push(Block::Opaque { provider: "gemini".into(), raw: p.clone() });
        }
    }
    (blocks, results)
}

pub fn decode_request(model: &str, body: Value, stream: bool) -> Result<Conversation, LvError> {
    let Value::Object(mut obj) = body else {
        return Err(LvError::bad_request("request body must be a JSON object"));
    };
    let mut conv = Conversation { model: model.to_string(), stream, stream_include_usage: true, ..Default::default() };
    if let Some(parts) = obj.get("systemInstruction").and_then(|s| s.get("parts")).and_then(Value::as_array) {
        conv.system = decode_parts(parts).0;
    }
    let contents = obj
        .get("contents")
        .and_then(Value::as_array)
        .filter(|c| !c.is_empty())
        .ok_or_else(|| LvError::bad_request("`contents` must be a non-empty array").with_param("contents"))?;
    for c in contents {
        let (blocks, results) =
            decode_parts(c.get("parts").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]));
        if !results.is_empty() {
            conv.turns.push(Turn::new(Role::Tool, results));
        }
        if !blocks.is_empty() {
            let role =
                if c.get("role").and_then(Value::as_str) == Some("model") { Role::Assistant } else { Role::User };
            conv.turns.push(Turn::new(role, blocks));
        }
    }
    for t in obj.get("tools").and_then(Value::as_array).into_iter().flatten() {
        let Some(decls) = t.get("functionDeclarations").and_then(Value::as_array) else {
            return Err(LvError::bad_request(
                "built-in Gemini tools (search, code execution) are not supported through the gateway yet",
            )
            .with_param("tools"));
        };
        for d in decls {
            conv.tools.push(ToolDef {
                name: d["name"].as_str().unwrap_or_default().to_string(),
                description: d.get("description").and_then(Value::as_str).map(String::from),
                parameters: d
                    .get("parametersJsonSchema")
                    .or_else(|| d.get("parameters"))
                    .cloned()
                    .unwrap_or_else(|| json!({"type": "object"})),
                strict: None,
            });
        }
    }
    if let Some(cfg) = obj.get("toolConfig").and_then(|t| t.get("functionCallingConfig")) {
        let allowed: Vec<&str> = cfg
            .get("allowedFunctionNames")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        conv.tool_choice = match cfg.get("mode").and_then(Value::as_str) {
            Some("NONE") => Some(ToolChoice::None),
            Some("ANY") if allowed.len() == 1 => Some(ToolChoice::Tool(allowed[0].to_string())),
            Some("ANY") => Some(ToolChoice::Required),
            Some("AUTO") => Some(ToolChoice::Auto),
            _ => None,
        };
    }
    let gc = obj.get("generationConfig").cloned().unwrap_or(Value::Null);
    let u32_of = |k: &str| gc.get(k).and_then(Value::as_u64).map(|v| v as u32);
    conv.generation = GenerationParams {
        max_tokens: u32_of("maxOutputTokens"),
        temperature: gc.get("temperature").and_then(Value::as_f64),
        top_p: gc.get("topP").and_then(Value::as_f64),
        top_k: u32_of("topK"),
        stop: gc
            .get("stopSequences")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|s| s.as_str().map(String::from)).collect())
            .unwrap_or_default(),
        presence_penalty: gc.get("presencePenalty").and_then(Value::as_f64),
        frequency_penalty: gc.get("frequencyPenalty").and_then(Value::as_f64),
        seed: gc.get("seed").and_then(Value::as_i64),
        n: u32_of("candidateCount"),
        ..Default::default()
    };
    if let Some(schema) = gc.get("responseJsonSchema").or_else(|| gc.get("responseSchema")) {
        conv.output = OutputSpec::JsonSchema { name: "response".into(), schema: schema.clone(), strict: None };
    } else if gc.get("responseMimeType").and_then(Value::as_str) == Some("application/json") {
        conv.output = OutputSpec::JsonObject;
    }
    if let Some(b) = gc.pointer("/thinkingConfig/thinkingBudget").and_then(Value::as_i64) {
        conv.reasoning = Some(if b == 0 {
            ReasoningSpec { effort: Some("none".into()), budget_tokens: None }
        } else {
            ReasoningSpec { effort: None, budget_tokens: (b > 0).then_some(b as u32) }
        });
    }
    for k in ["contents", "systemInstruction", "tools", "toolConfig", "generationConfig"] {
        obj.remove(k);
    }
    conv.extra_params = obj;
    Ok(conv)
}

fn finish_reason(r: &FinishReason) -> &'static str {
    match r {
        FinishReason::Stop | FinishReason::ToolCalls => "STOP",
        FinishReason::Length => "MAX_TOKENS",
        FinishReason::ContentFilter => "SAFETY",
        FinishReason::Other(_) => "OTHER",
    }
}

pub fn encode_usage(u: &Usage) -> Value {
    json!({
        "promptTokenCount": u.prompt_tokens,
        "candidatesTokenCount": u.completion_tokens.saturating_sub(u.reasoning_tokens),
        "thoughtsTokenCount": u.reasoning_tokens,
        "cachedContentTokenCount": u.cache_read_tokens,
        "totalTokenCount": u.total_tokens,
    })
}

fn encode_part(b: &Block) -> Option<Value> {
    Some(match b {
        Block::Text { text, .. } | Block::Refusal { text } => json!({"text": text}),
        Block::Thinking { text, signature, redacted: false } => {
            let mut p = json!({"text": text, "thought": true});
            if let Some(s) = signature {
                p["thoughtSignature"] = s.clone().into();
            }
            p
        }
        Block::ToolCall { id, name, arguments } => {
            json!({"functionCall": {"id": id, "name": name, "args": serde_json::from_str::<Value>(arguments).unwrap_or_else(|_| json!({}))}})
        }
        Block::Opaque { provider, raw } if provider == "gemini" || provider == "vertex_ai" => raw.clone(),
        _ => return None,
    })
}

pub fn encode_response(out: &ModelOutput) -> Value {
    let candidates: Vec<Value> = out
        .choices
        .iter()
        .map(|c| {
            json!({
                "index": c.index,
                "content": {"role": "model", "parts": c.blocks.iter().filter_map(encode_part).collect::<Vec<_>>()},
                "finishReason": c.finish_reason.as_ref().map(finish_reason),
            })
        })
        .collect();
    let mut v = json!({"candidates": candidates, "modelVersion": out.model, "responseId": out.id});
    if let Some(u) = &out.usage {
        v["usageMetadata"] = encode_usage(u);
    }
    v
}

/// The `domain` of the `ErrorInfo` that carries an error's stable code.
pub const ERROR_DOMAIN: &str = "llmvega";

/// Google-style error body: `{"error": {"code", "message", "status", "details"}}`, with the
/// stable code (`rate_limited`, …) as the reason of a `google.rpc.ErrorInfo` in `details`.
pub fn encode_error(e: &LvError) -> Value {
    let status = match e.kind {
        ErrorKind::Authentication => "UNAUTHENTICATED",
        ErrorKind::PermissionDenied => "PERMISSION_DENIED",
        ErrorKind::NotFound => "NOT_FOUND",
        ErrorKind::RateLimit | ErrorKind::BudgetExceeded | ErrorKind::BudgetExceededPayment => "RESOURCE_EXHAUSTED",
        ErrorKind::ServiceUnavailable | ErrorKind::NoDeploymentsAvailable => "UNAVAILABLE",
        ErrorKind::Timeout => "DEADLINE_EXCEEDED",
        ErrorKind::InternalServer | ErrorKind::ApiConnection => "INTERNAL",
        _ => "INVALID_ARGUMENT",
    };
    let reason = json!({
        "@type": "type.googleapis.com/google.rpc.ErrorInfo",
        "reason": e.kind.code().to_ascii_uppercase(),
        "domain": ERROR_DOMAIN,
    });
    json!({"error": {"code": e.status(), "message": e.message, "status": status, "details": [reason]}})
}

/// Turns IR deltas into `streamGenerateContent` chunks. Function calls are sent whole, as Gemini
/// does, once their arguments are complete.
#[derive(Default)]
pub struct ChunkEncoder {
    id: String,
    model: String,
    calls: Vec<(String, String, String)>,
    finish: Option<FinishReason>,
    usage: Option<Usage>,
}

impl ChunkEncoder {
    fn chunk(&self, parts: Vec<Value>) -> Value {
        json!({"candidates": [{"index": 0, "content": {"role": "model", "parts": parts}}], "modelVersion": self.model, "responseId": self.id})
    }

    pub fn encode(&mut self, delta: &OutputDelta) -> Option<Value> {
        match delta {
            OutputDelta::Start { id, model, .. } => {
                self.id = id.clone();
                self.model = model.clone();
                None
            }
            OutputDelta::Text { choice: 0, text } => Some(self.chunk(vec![json!({"text": text})])),
            OutputDelta::Thinking { choice: 0, text } => Some(self.chunk(vec![json!({"text": text, "thought": true})])),
            OutputDelta::ToolCallStart { choice: 0, id, name, .. } => {
                self.calls.push((id.clone(), name.clone(), String::new()));
                None
            }
            OutputDelta::ToolCallArguments { choice: 0, fragment, .. } => {
                if let Some(c) = self.calls.last_mut() {
                    c.2.push_str(fragment);
                }
                None
            }
            OutputDelta::Finish { choice: 0, reason } => {
                self.finish = Some(reason.clone());
                None
            }
            OutputDelta::Usage { usage } => {
                self.usage = Some(*usage);
                None
            }
            _ => None,
        }
    }

    /// Final chunk: pending function calls, finish reason and usage.
    pub fn finish(&mut self) -> Value {
        let parts: Vec<Value> = self
            .calls
            .drain(..)
            .map(|(id, name, args)| json!({"functionCall": {"id": id, "name": name, "args": serde_json::from_str::<Value>(&args).unwrap_or_else(|_| json!({}))}}))
            .collect();
        let mut c = self.chunk(parts);
        c["candidates"][0]["finishReason"] = self.finish.as_ref().map(finish_reason).unwrap_or("STOP").into();
        if let Some(u) = &self.usage {
            c["usageMetadata"] = encode_usage(u);
        }
        c
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Choice;

    #[test]
    fn decodes_generate_content_request() {
        let conv = decode_request(
            "gemini-x",
            json!({
                "systemInstruction": {"parts": [{"text": "sys"}]},
                "contents": [
                    {"role": "user", "parts": [{"text": "weather?"}, {"inlineData": {"mimeType": "image/png", "data": "QQ=="}}]},
                    {"role": "model", "parts": [{"functionCall": {"name": "get_weather", "args": {"city": "Paris"}}}]},
                    {"role": "user", "parts": [{"functionResponse": {"name": "get_weather", "response": {"temp": 20}}}, {"text": "thanks"}]}
                ],
                "tools": [{"functionDeclarations": [{"name": "get_weather", "parameters": {"type": "object"}}]}],
                "toolConfig": {"functionCallingConfig": {"mode": "ANY", "allowedFunctionNames": ["get_weather"]}},
                "generationConfig": {"maxOutputTokens": 64, "temperature": 0.2, "stopSequences": ["X"], "responseMimeType": "application/json", "thinkingConfig": {"thinkingBudget": 0}},
                "safetySettings": []
            }),
            true,
        )
        .unwrap();
        assert_eq!(conv.system, vec![Block::text("sys")]);
        let roles: Vec<Role> = conv.turns.iter().map(|t| t.role).collect();
        assert_eq!(roles, vec![Role::User, Role::Assistant, Role::Tool, Role::User]);
        assert!(matches!(&conv.turns[1].blocks[0], Block::ToolCall { id, .. } if id == "get_weather"));
        assert!(
            matches!(&conv.turns[2].blocks[0], Block::ToolResult { tool_call_id, .. } if tool_call_id == "get_weather")
        );
        assert_eq!(conv.tool_choice, Some(ToolChoice::Tool("get_weather".into())));
        assert_eq!(conv.output, OutputSpec::JsonObject);
        assert_eq!(conv.reasoning.as_ref().unwrap().effort.as_deref(), Some("none"));
        assert_eq!(conv.generation.max_tokens, Some(64));
        assert!(conv.stream);
        assert!(conv.extra_params.contains_key("safetySettings"));
        assert!(decode_request("m", json!({"contents": []}), false).is_err());
    }

    #[test]
    fn encodes_response_and_stream() {
        let out = ModelOutput {
            id: "r1".into(),
            model: "m".into(),
            choices: vec![Choice {
                index: 0,
                blocks: vec![Block::text("hi")],
                finish_reason: Some(FinishReason::Length),
            }],
            usage: Some(Usage {
                prompt_tokens: 4,
                completion_tokens: 6,
                total_tokens: 10,
                reasoning_tokens: 2,
                ..Default::default()
            }),
            ..Default::default()
        };
        let v = encode_response(&out);
        assert_eq!(v["candidates"][0]["content"]["parts"][0]["text"], "hi");
        assert_eq!(v["candidates"][0]["finishReason"], "MAX_TOKENS");
        assert_eq!(v["usageMetadata"]["candidatesTokenCount"], 4);

        let mut e = ChunkEncoder::default();
        assert!(e.encode(&OutputDelta::Start { id: "r".into(), model: "m".into(), created: 0 }).is_none());
        let c = e.encode(&OutputDelta::Text { choice: 0, text: "He".into() }).unwrap();
        assert_eq!(c["candidates"][0]["content"]["parts"][0]["text"], "He");
        e.encode(&OutputDelta::ToolCallStart { choice: 0, index: 0, id: "c1".into(), name: "f".into() });
        e.encode(&OutputDelta::ToolCallArguments { choice: 0, index: 0, fragment: "{\"a\":1}".into() });
        e.encode(&OutputDelta::Finish { choice: 0, reason: FinishReason::ToolCalls });
        e.encode(&OutputDelta::Usage { usage: Usage::new(1, 2) });
        let last = e.finish();
        assert_eq!(last["candidates"][0]["content"]["parts"][0]["functionCall"]["args"], json!({"a": 1}));
        assert_eq!(last["candidates"][0]["finishReason"], "STOP");
        assert_eq!(last["usageMetadata"]["totalTokenCount"], 3);
    }

    #[test]
    fn errors_use_google_shape() {
        let v = encode_error(&LvError::new(ErrorKind::RateLimit, "slow"));
        assert_eq!(
            v,
            json!({"error": {"code": 429, "message": "slow", "status": "RESOURCE_EXHAUSTED", "details": [
                {"@type": "type.googleapis.com/google.rpc.ErrorInfo", "reason": "RATE_LIMITED", "domain": "llmvega"}
            ]}})
        );
    }
}
