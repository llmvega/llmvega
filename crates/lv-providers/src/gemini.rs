//! Google Gemini API (`generateContent`, `streamGenerateContent`, `batchEmbedContents`).
//!
//! The request/response codec is shared with Vertex AI, which serves the same format behind a
//! different URL and OAuth authentication.

use std::{collections::HashMap, time::Duration};

use lv_http::SseEvent;
use lv_types::{
    Block, Choice, Conversation, EmbeddingInput, EmbeddingOutput, EmbeddingRequest, EmbeddingVector, ErrorKind,
    FinishReason, LvError, MediaSource, ModelOutput, OutputDelta, OutputSpec, Role, ToolChoice, TransformReport, Usage,
};
use serde_json::{Map, Value, json};

use crate::{HttpRequest, ProviderAdapter, StreamParser, Target, errors, resolve_api_key};

const DEFAULT_BASE: &str = "https://generativelanguage.googleapis.com";

#[derive(Debug, Clone, Default)]
pub struct GeminiAdapter;

impl GeminiAdapter {
    fn url(&self, target: &Target, action: &str) -> String {
        let base = target.api_base.clone().unwrap_or_else(|| DEFAULT_BASE.into());
        let model = target.model.strip_prefix("models/").unwrap_or(&target.model);
        format!("{}/v1beta/models/{model}:{action}", base.trim_end_matches('/'))
    }

    fn headers(&self, target: &Target) -> Result<Vec<(String, String)>, LvError> {
        let key = resolve_api_key(target, Some("GEMINI_API_KEY"))
            .or_else(|| std::env::var("GOOGLE_API_KEY").ok().filter(|k| !k.is_empty()))
            .ok_or_else(|| {
                LvError::new(
                    ErrorKind::Authentication,
                    "no API key for provider `gemini`: set `api_key` on the deployment or GEMINI_API_KEY",
                )
                .with_provider("gemini")
            })?;
        let mut h =
            vec![("content-type".to_string(), "application/json".to_string()), ("x-goog-api-key".to_string(), key)];
        h.extend(target.headers.iter().map(|(k, v)| (k.to_lowercase(), v.clone())));
        Ok(h)
    }
}

impl ProviderAdapter for GeminiAdapter {
    fn id(&self) -> &str {
        "gemini"
    }

    fn pass_through(
        &self,
        target: &Target,
        _method: &str,
        path: &str,
        _body: &[u8],
    ) -> Result<(String, Vec<(String, String)>), LvError> {
        let base = target.api_base.clone().unwrap_or_else(|| DEFAULT_BASE.into());
        Ok((crate::join_url(&base, path), crate::without_content_type(self.headers(target)?)))
    }

    fn build_chat(
        &self,
        conv: &Conversation,
        target: &Target,
        report: &mut TransformReport,
    ) -> Result<HttpRequest, LvError> {
        let action = if conv.stream { "streamGenerateContent?alt=sse" } else { "generateContent" };
        Ok(HttpRequest {
            url: self.url(target, action),
            headers: self.headers(target)?,
            body: encode_request(conv, "gemini", report),
        })
    }

    fn parse_chat(&self, body: &Value, target: &Target) -> Result<ModelOutput, LvError> {
        parse_response(body, &target.model, "gemini")
    }

    fn stream_parser(&self, _target: &Target) -> Box<dyn StreamParser> {
        Box::new(GeminiStreamParser::new("gemini"))
    }

    fn classify_error(&self, status: u16, retry_after: Option<Duration>, body: &str) -> LvError {
        errors::from_openai_style("gemini", status, retry_after, body)
    }

    fn media(
        &self,
        path: &str,
        body: &crate::exec::ForwardBody,
        target: &Target,
    ) -> Option<Result<crate::media::MediaFlow, LvError>> {
        crate::media::MediaKind::of(path)?;
        let headers = match self.headers(target) {
            Ok(h) => h,
            Err(e) => return Some(Err(e)),
        };
        crate::google_media::flow("gemini", path, body, &target.model, |action| Ok(self.url(target, action)), headers)
    }

    fn build_embedding(&self, req: &EmbeddingRequest, target: &Target) -> Result<HttpRequest, LvError> {
        let model = format!("models/{}", target.model.strip_prefix("models/").unwrap_or(&target.model));
        let requests: Vec<Value> = req
            .inputs
            .iter()
            .map(|i| {
                let text = match i {
                    EmbeddingInput::Text(t) => Ok(t.clone()),
                    EmbeddingInput::Tokens(_) => {
                        Err(LvError::bad_request("gemini embeddings accept text input only").with_param("input"))
                    }
                }?;
                let mut r = json!({"model": model, "content": {"parts": [{"text": text}]}});
                if let Some(d) = req.dimensions {
                    r["outputDimensionality"] = d.into();
                }
                if let Some(t) = req.extra_params.get("task_type") {
                    r["taskType"] = t.clone();
                }
                Ok(r)
            })
            .collect::<Result<_, LvError>>()?;
        Ok(HttpRequest {
            url: self.url(target, "batchEmbedContents"),
            headers: self.headers(target)?,
            body: json!({"requests": requests}),
        })
    }

    fn parse_embedding(&self, body: &Value, target: &Target) -> Result<EmbeddingOutput, LvError> {
        let embeddings = body.get("embeddings").and_then(Value::as_array).ok_or_else(|| {
            LvError::internal("gemini embedding response has no `embeddings`").with_provider("gemini")
        })?;
        Ok(EmbeddingOutput {
            model: target.model.clone(),
            data: embeddings
                .iter()
                .map(|e| {
                    EmbeddingVector::Float(
                        e["values"]
                            .as_array()
                            .map(|v| v.iter().filter_map(Value::as_f64).map(|f| f as f32).collect())
                            .unwrap_or_default(),
                    )
                })
                .collect(),
            usage: Usage::default(),
        })
    }
}

// ---------------------------------------------------------------------------------------------
// Request encoding
// ---------------------------------------------------------------------------------------------

/// JSON Schema keywords Gemini's OpenAPI-subset `parameters`/`responseSchema` accept.
const SCHEMA_KEYS: &[&str] = &[
    "type",
    "format",
    "title",
    "description",
    "nullable",
    "enum",
    "maxItems",
    "minItems",
    "properties",
    "required",
    "minProperties",
    "maxProperties",
    "minLength",
    "maxLength",
    "pattern",
    "example",
    "anyOf",
    "propertyOrdering",
    "default",
    "items",
    "minimum",
    "maximum",
];

/// Drops unsupported keywords and turns `type: [T, "null"]` into `type: T, nullable: true`.
pub fn sanitize_schema(schema: &Value) -> Value {
    match schema {
        Value::Object(obj) => {
            let mut out = Map::new();
            for (k, v) in obj {
                if !SCHEMA_KEYS.contains(&k.as_str()) {
                    continue;
                }
                let v = match k.as_str() {
                    "properties" => Value::Object(
                        v.as_object()
                            .map(|p| p.iter().map(|(n, s)| (n.clone(), sanitize_schema(s))).collect())
                            .unwrap_or_default(),
                    ),
                    "items" => sanitize_schema(v),
                    "anyOf" => {
                        Value::Array(v.as_array().map(|a| a.iter().map(sanitize_schema).collect()).unwrap_or_default())
                    }
                    "type" => match v {
                        Value::Array(types) => {
                            if types.iter().any(|t| t == "null") {
                                out.insert("nullable".into(), true.into());
                            }
                            types.iter().find(|t| *t != "null").cloned().unwrap_or_else(|| "string".into())
                        }
                        other => other.clone(),
                    },
                    _ => v.clone(),
                };
                out.insert(k.clone(), v);
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

fn media_part(source: &MediaSource, fallback_mime: &str, report: &mut TransformReport) -> Option<Value> {
    match source {
        MediaSource::Base64 { media_type, data } => Some(json!({"inlineData": {"mimeType": media_type, "data": data}})),
        MediaSource::Url { url } => {
            let mime = mime_from_url(url).unwrap_or(fallback_mime);
            Some(json!({"fileData": {"mimeType": mime, "fileUri": url}}))
        }
        MediaSource::FileId { file_id } => {
            report.drop("file_id");
            let _ = file_id;
            None
        }
    }
}

fn mime_from_url(url: &str) -> Option<&'static str> {
    let ext = url.split(['?', '#']).next()?.rsplit('.').next()?.to_lowercase();
    Some(match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "pdf" => "application/pdf",
        "mp3" => "audio/mp3",
        "wav" => "audio/wav",
        "mp4" => "video/mp4",
        _ => return None,
    })
}

fn encode_parts(
    blocks: &[Block],
    tool_names: &HashMap<String, String>,
    provider: &str,
    report: &mut TransformReport,
) -> Vec<Value> {
    let mut parts = Vec::new();
    for b in blocks {
        match b {
            Block::Text { text, .. } | Block::Refusal { text } => {
                if !text.is_empty() {
                    parts.push(json!({"text": text}));
                }
            }
            Block::Image { source, .. } => parts.extend(media_part(source, "image/jpeg", report)),
            Block::Audio { source, .. } => parts.extend(media_part(source, "audio/wav", report)),
            Block::Document { source, .. } => parts.extend(media_part(source, "application/pdf", report)),
            Block::Thinking { text, signature, redacted } => {
                if *redacted {
                    report.drop("redacted_thinking");
                } else if let Some(sig) = signature {
                    parts.push(json!({"text": text, "thought": true, "thoughtSignature": sig}));
                } else {
                    report.drop("unsigned_thinking_blocks");
                }
            }
            Block::ToolCall { id, name, arguments } => {
                let args: Value = serde_json::from_str(arguments).unwrap_or_else(|_| {
                    report.drop("invalid_tool_call_arguments");
                    json!({})
                });
                let mut fc = json!({"name": name, "args": args});
                if !id.is_empty() && !id.starts_with("call_gemini_") {
                    fc["id"] = id.clone().into();
                }
                parts.push(json!({"functionCall": fc}));
            }
            Block::ToolResult { tool_call_id, content, is_error } => {
                let name = tool_names.get(tool_call_id).cloned().unwrap_or_else(|| {
                    report.drop("tool_result_without_matching_call");
                    tool_call_id.clone()
                });
                let text: String = content.iter().filter_map(Block::as_text).collect();
                let result: Value = serde_json::from_str(&text).unwrap_or(Value::String(text));
                let key = if *is_error { "error" } else { "result" };
                parts.push(json!({"functionResponse": {"name": name, "response": {key: result}}}));
            }
            Block::Opaque { provider: p, raw } if p == provider => parts.push(raw.clone()),
            Block::Opaque { provider: p, .. } => report.drop(format!("opaque_block.{p}")),
        }
    }
    parts
}

pub fn encode_request(conv: &Conversation, provider: &str, report: &mut TransformReport) -> Value {
    // Gemini's functionResponse is keyed by function name, so map call ids back to names.
    let tool_names: HashMap<String, String> = conv
        .turns
        .iter()
        .flat_map(|t| t.blocks.iter())
        .filter_map(|b| match b {
            Block::ToolCall { id, name, .. } => Some((id.clone(), name.clone())),
            _ => None,
        })
        .collect();
    let mut system_parts = encode_parts(&conv.system, &tool_names, provider, report);
    let mut contents: Vec<(&'static str, Vec<Value>)> = Vec::new();
    for turn in &conv.turns {
        let role = match turn.role {
            Role::System => {
                report.emulate("system_message_moved_to_top");
                system_parts.extend(encode_parts(&turn.blocks, &tool_names, provider, report));
                continue;
            }
            Role::User | Role::Tool => "user",
            Role::Assistant => "model",
        };
        let parts = encode_parts(&turn.blocks, &tool_names, provider, report);
        if parts.is_empty() {
            continue;
        }
        match contents.last_mut() {
            Some((r, last)) if *r == role => last.extend(parts),
            _ => contents.push((role, parts)),
        }
    }
    let mut body = Map::new();
    body.insert(
        "contents".into(),
        Value::Array(contents.into_iter().map(|(role, parts)| json!({"role": role, "parts": parts})).collect()),
    );
    if !system_parts.is_empty() {
        body.insert("systemInstruction".into(), json!({"parts": system_parts}));
    }

    let g = &conv.generation;
    let mut gc = Map::new();
    let mut put = |k: &str, v: Option<Value>| {
        if let Some(v) = v {
            gc.insert(k.into(), v);
        }
    };
    put("maxOutputTokens", g.max_tokens.map(Into::into));
    put("temperature", g.temperature.map(Into::into));
    put("topP", g.top_p.map(Into::into));
    put("topK", g.top_k.map(Into::into));
    put("presencePenalty", g.presence_penalty.map(Into::into));
    put("frequencyPenalty", g.frequency_penalty.map(Into::into));
    put("seed", g.seed.map(Into::into));
    put("candidateCount", g.n.map(Into::into));
    put("responseLogprobs", g.logprobs.map(Into::into));
    put("logprobs", g.top_logprobs.map(Into::into));
    if !g.stop.is_empty() {
        gc.insert("stopSequences".into(), json!(g.stop));
    }
    if g.logit_bias.is_some() {
        report.drop("logit_bias");
    }
    match &conv.output {
        OutputSpec::Text => {}
        OutputSpec::JsonObject => {
            gc.insert("responseMimeType".into(), "application/json".into());
        }
        OutputSpec::JsonSchema { schema, .. } => {
            gc.insert("responseMimeType".into(), "application/json".into());
            gc.insert("responseSchema".into(), sanitize_schema(schema));
        }
    }
    if let Some(r) = &conv.reasoning {
        let budget = match (r.budget_tokens, r.effort.as_deref()) {
            (Some(b), _) => Some(b as i64),
            (None, Some("none")) => Some(0),
            (None, Some("minimal") | Some("low")) => Some(1024),
            (None, Some("medium")) => Some(8192),
            (None, Some(_)) => Some(24_576),
            (None, None) => None,
        };
        if let Some(b) = budget {
            if r.budget_tokens.is_none() {
                report.emulate("reasoning_effort_as_thinking_budget");
            }
            gc.insert("thinkingConfig".into(), json!({"thinkingBudget": b, "includeThoughts": b != 0}));
        }
    }
    if !gc.is_empty() {
        body.insert("generationConfig".into(), Value::Object(gc));
    }

    if !conv.tools.is_empty() {
        let decls: Vec<Value> = conv
            .tools
            .iter()
            .map(|t| {
                let mut d = json!({"name": t.name, "parameters": sanitize_schema(&t.parameters)});
                if let Some(desc) = &t.description {
                    d["description"] = desc.clone().into();
                }
                d
            })
            .collect();
        body.insert("tools".into(), json!([{"functionDeclarations": decls}]));
    }
    if let Some(choice) = &conv.tool_choice {
        let cfg = match choice {
            ToolChoice::Auto => json!({"mode": "AUTO"}),
            ToolChoice::None => json!({"mode": "NONE"}),
            ToolChoice::Required => json!({"mode": "ANY"}),
            ToolChoice::Tool(name) => json!({"mode": "ANY", "allowedFunctionNames": [name]}),
        };
        body.insert("toolConfig".into(), json!({"functionCallingConfig": cfg}));
    }
    if conv.parallel_tool_calls.is_some() {
        report.drop("parallel_tool_calls");
    }
    for k in conv.extra_params.keys() {
        report.drop(k.clone());
    }
    if let Some(opts) = conv.provider_options(provider) {
        for (k, v) in opts {
            body.insert(k.clone(), v.clone());
        }
    }
    Value::Object(body)
}

// ---------------------------------------------------------------------------------------------
// Responses
// ---------------------------------------------------------------------------------------------

pub fn parse_finish_reason(r: &str, has_tool_calls: bool) -> FinishReason {
    match r {
        "STOP" if has_tool_calls => FinishReason::ToolCalls,
        "STOP" => FinishReason::Stop,
        "MAX_TOKENS" => FinishReason::Length,
        "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII" | "IMAGE_SAFETY" => {
            FinishReason::ContentFilter
        }
        "MALFORMED_FUNCTION_CALL" => FinishReason::Other("malformed_function_call".into()),
        other => FinishReason::Other(other.to_lowercase()),
    }
}

pub fn parse_usage(u: &Value) -> Usage {
    let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
    let prompt = n("promptTokenCount") + n("toolUsePromptTokenCount");
    let thoughts = n("thoughtsTokenCount");
    let completion = n("candidatesTokenCount") + thoughts;
    Usage {
        prompt_tokens: prompt,
        completion_tokens: completion,
        total_tokens: prompt + completion,
        cache_read_tokens: n("cachedContentTokenCount"),
        cache_write_tokens: 0,
        cache_write_1h_tokens: 0,
        reasoning_tokens: thoughts,
        estimated: false,
        ..Default::default()
    }
}

fn parse_parts(parts: &[Value], provider: &str, call_counter: &mut u32) -> Vec<Block> {
    let mut blocks = Vec::new();
    for p in parts {
        if let Some(fc) = p.get("functionCall") {
            *call_counter += 1;
            blocks.push(Block::ToolCall {
                id: fc
                    .get("id")
                    .and_then(Value::as_str)
                    .map(String::from)
                    .unwrap_or_else(|| format!("call_gemini_{call_counter}")),
                name: fc["name"].as_str().unwrap_or_default().to_string(),
                arguments: fc.get("args").map(Value::to_string).unwrap_or_else(|| "{}".into()),
            });
        } else if let Some(t) = p.get("text").and_then(Value::as_str) {
            if p.get("thought").and_then(Value::as_bool) == Some(true) {
                blocks.push(Block::Thinking {
                    text: t.to_string(),
                    signature: p.get("thoughtSignature").and_then(Value::as_str).map(String::from),
                    redacted: false,
                });
            } else {
                blocks.push(Block::text(t));
            }
        } else {
            blocks.push(Block::Opaque { provider: provider.into(), raw: p.clone() });
        }
    }
    blocks
}

pub fn parse_response(body: &Value, model: &str, provider: &str) -> Result<ModelOutput, LvError> {
    let candidates = body.get("candidates").and_then(Value::as_array).cloned().unwrap_or_default();
    if candidates.is_empty()
        && let Some(reason) = body.pointer("/promptFeedback/blockReason").and_then(Value::as_str)
    {
        return Err(LvError::new(ErrorKind::ContentPolicyViolation, format!("prompt blocked by provider: {reason}"))
            .with_provider(provider));
    }
    let mut counter = 0;
    let choices = candidates
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let parts = c.pointer("/content/parts").and_then(Value::as_array).cloned().unwrap_or_default();
            let blocks = parse_parts(&parts, provider, &mut counter);
            let has_calls = blocks.iter().any(|b| matches!(b, Block::ToolCall { .. }));
            Choice {
                index: c.get("index").and_then(Value::as_u64).unwrap_or(i as u64) as u32,
                finish_reason: c.get("finishReason").and_then(Value::as_str).map(|r| parse_finish_reason(r, has_calls)),
                blocks,
            }
        })
        .collect();
    let mut out = ModelOutput {
        id: body.get("responseId").and_then(Value::as_str).unwrap_or_default().to_string(),
        model: body.get("modelVersion").and_then(Value::as_str).unwrap_or(model).to_string(),
        created: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0),
        choices,
        usage: body.get("usageMetadata").map(parse_usage),
        ..Default::default()
    };
    if let Some(g) = candidates.first().and_then(|c| c.get("groundingMetadata")) {
        out.provider_fields.insert("grounding_metadata".into(), g.clone());
    }
    Ok(out)
}

pub struct GeminiStreamParser {
    provider: String,
    started: bool,
    calls: u32,
    tool_calls_seen: bool,
}

impl GeminiStreamParser {
    pub fn new(provider: &str) -> Self {
        Self { provider: provider.into(), started: false, calls: 0, tool_calls_seen: false }
    }
}

impl StreamParser for GeminiStreamParser {
    fn parse(&mut self, event: &SseEvent) -> Result<Option<Vec<OutputDelta>>, LvError> {
        if event.data.trim().is_empty() {
            return Ok(Some(vec![]));
        }
        let chunk: Value = serde_json::from_str(&event.data).map_err(|e| {
            LvError::new(ErrorKind::ApiConnection, format!("malformed stream chunk: {e}")).with_provider(&self.provider)
        })?;
        if let Some(err) = chunk.get("error") {
            let status = err.get("code").and_then(Value::as_u64).unwrap_or(500) as u16;
            return Err(errors::from_openai_style(&self.provider, status, None, &chunk.to_string()));
        }
        let mut out = Vec::new();
        if !self.started {
            self.started = true;
            out.push(OutputDelta::Start {
                id: chunk.get("responseId").and_then(Value::as_str).unwrap_or_default().to_string(),
                model: chunk.get("modelVersion").and_then(Value::as_str).unwrap_or_default().to_string(),
                created: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0),
            });
        }
        let cand = chunk.pointer("/candidates/0");
        let parts =
            cand.and_then(|c| c.pointer("/content/parts")).and_then(Value::as_array).cloned().unwrap_or_default();
        for b in parse_parts(&parts, &self.provider, &mut self.calls) {
            match b {
                Block::Text { text, .. } => out.push(OutputDelta::Text { choice: 0, text }),
                Block::Thinking { text, signature, .. } => {
                    out.push(OutputDelta::Thinking { choice: 0, text });
                    if let Some(s) = signature {
                        out.push(OutputDelta::ThinkingSignature { choice: 0, signature: s });
                    }
                }
                Block::ToolCall { id, name, arguments } => {
                    // Gemini sends each function call whole, in a single chunk.
                    self.tool_calls_seen = true;
                    let index = self.calls - 1;
                    out.push(OutputDelta::ToolCallStart { choice: 0, index, id, name });
                    out.push(OutputDelta::ToolCallArguments { choice: 0, index, fragment: arguments });
                }
                _ => {}
            }
        }
        if let Some(r) = cand.and_then(|c| c.get("finishReason")).and_then(Value::as_str) {
            out.push(OutputDelta::Finish { choice: 0, reason: parse_finish_reason(r, self.tool_calls_seen) });
            // Usage metadata is cumulative; the copy on the final chunk is authoritative.
            if let Some(u) = chunk.get("usageMetadata") {
                out.push(OutputDelta::Usage { usage: parse_usage(u) });
            }
        }
        Ok(Some(out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Secret;
    use lv_types::wire::openai_chat::decode_request;

    fn target() -> Target {
        Target {
            provider: "gemini".into(),
            model: "gemini-2.5-flash".into(),
            api_key: Some(Secret::new("g-key")),
            ..Default::default()
        }
    }

    #[test]
    fn urls_and_auth() {
        let conv =
            decode_request(json!({"model": "x", "stream": true, "messages": [{"role": "user", "content": "hi"}]}))
                .unwrap();
        let req = GeminiAdapter.build_chat(&conv, &target(), &mut TransformReport::default()).unwrap();
        assert_eq!(
            req.url,
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-flash:streamGenerateContent?alt=sse"
        );
        assert!(req.headers.contains(&("x-goog-api-key".into(), "g-key".into())));
    }

    #[test]
    fn encodes_contents_tools_and_config() {
        let conv = decode_request(json!({
            "model": "x",
            "messages": [
                {"role": "system", "content": "sys"},
                {"role": "user", "content": [{"type": "text", "text": "look"}, {"type": "image_url", "image_url": {"url": "data:image/png;base64,QQ=="}}]},
                {"role": "assistant", "content": null, "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "weather", "arguments": "{\"city\":\"Paris\"}"}}]},
                {"role": "tool", "tool_call_id": "c1", "content": "{\"temp\":20}"}
            ],
            "max_tokens": 50, "temperature": 0.3, "stop": "END",
            "tools": [{"type": "function", "function": {"name": "weather", "parameters": {
                "type": "object", "additionalProperties": false, "$schema": "x",
                "properties": {"city": {"type": ["string", "null"]}}, "required": ["city"]}}}],
            "tool_choice": {"type": "function", "function": {"name": "weather"}},
            "response_format": {"type": "json_object"},
            "reasoning_effort": "low"
        }))
        .unwrap();
        let mut report = TransformReport::default();
        let body = encode_request(&conv, "gemini", &mut report);
        assert_eq!(body["systemInstruction"], json!({"parts": [{"text": "sys"}]}));
        assert_eq!(body["contents"][0]["parts"][1], json!({"inlineData": {"mimeType": "image/png", "data": "QQ=="}}));
        assert_eq!(body["contents"][1]["role"], "model");
        assert_eq!(
            body["contents"][1]["parts"][0]["functionCall"],
            json!({"name": "weather", "args": {"city": "Paris"}, "id": "c1"})
        );
        assert_eq!(
            body["contents"][2]["parts"][0]["functionResponse"],
            json!({"name": "weather", "response": {"result": {"temp": 20}}})
        );
        assert_eq!(
            body["tools"][0]["functionDeclarations"][0]["parameters"],
            json!({"type": "object", "properties": {"city": {"type": "string", "nullable": true}}, "required": ["city"]})
        );
        assert_eq!(
            body["toolConfig"]["functionCallingConfig"],
            json!({"mode": "ANY", "allowedFunctionNames": ["weather"]})
        );
        let gc = &body["generationConfig"];
        assert_eq!((gc["maxOutputTokens"].clone(), gc["stopSequences"].clone()), (json!(50), json!(["END"])));
        assert_eq!(gc["responseMimeType"], "application/json");
        assert_eq!(gc["thinkingConfig"], json!({"thinkingBudget": 1024, "includeThoughts": true}));
        assert!(report.dropped.is_empty(), "{report:?}");
    }

    #[test]
    fn parses_response_with_calls_thoughts_and_usage() {
        let out = parse_response(
            &json!({
                "responseId": "r1", "modelVersion": "gemini-2.5-flash",
                "candidates": [{"index": 0, "finishReason": "STOP", "content": {"role": "model", "parts": [
                    {"text": "thinking...", "thought": true, "thoughtSignature": "sig"},
                    {"text": "Calling"},
                    {"functionCall": {"name": "weather", "args": {"city": "Paris"}}}
                ]}}],
                "usageMetadata": {"promptTokenCount": 10, "candidatesTokenCount": 5, "thoughtsTokenCount": 7, "cachedContentTokenCount": 4}
            }),
            "m",
            "gemini",
        )
        .unwrap();
        let c = &out.choices[0];
        assert_eq!(c.finish_reason, Some(FinishReason::ToolCalls));
        assert!(matches!(&c.blocks[0], Block::Thinking { signature: Some(s), .. } if s == "sig"));
        assert!(
            matches!(&c.blocks[2], Block::ToolCall { id, arguments, .. } if id == "call_gemini_1" && arguments == r#"{"city":"Paris"}"#)
        );
        let u = out.usage.unwrap();
        assert_eq!((u.prompt_tokens, u.completion_tokens, u.reasoning_tokens, u.cache_read_tokens), (10, 12, 7, 4));
    }

    #[test]
    fn blocked_prompts_are_content_policy_errors() {
        let err = parse_response(&json!({"promptFeedback": {"blockReason": "SAFETY"}}), "m", "gemini").unwrap_err();
        assert_eq!(err.kind, ErrorKind::ContentPolicyViolation);
    }

    #[test]
    fn stream_chunks() {
        let mut p = GeminiStreamParser::new("gemini");
        let ev = |v: Value| SseEvent { data: v.to_string(), ..Default::default() };
        let mut d = p
            .parse(&ev(json!({"responseId": "r", "candidates": [{"content": {"parts": [{"text": "Hel"}]}}]})))
            .unwrap()
            .unwrap();
        d.extend(
            p.parse(&ev(json!({"candidates": [{"content": {"parts": [{"functionCall": {"name": "f", "args": {"a": 1}}}]}, "finishReason": "STOP"}],
                               "usageMetadata": {"promptTokenCount": 2, "candidatesTokenCount": 3}})))
                .unwrap()
                .unwrap(),
        );
        assert!(matches!(&d[0], OutputDelta::Start { id, .. } if id == "r"));
        assert_eq!(d[1], OutputDelta::Text { choice: 0, text: "Hel".into() });
        assert!(matches!(&d[2], OutputDelta::ToolCallStart { name, index: 0, .. } if name == "f"));
        assert_eq!(d[3], OutputDelta::ToolCallArguments { choice: 0, index: 0, fragment: r#"{"a":1}"#.into() });
        assert_eq!(d[4], OutputDelta::Finish { choice: 0, reason: FinishReason::ToolCalls });
        assert!(matches!(d[5], OutputDelta::Usage { usage } if usage.total_tokens == 5));
    }
}
