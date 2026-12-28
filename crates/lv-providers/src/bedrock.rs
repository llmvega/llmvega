//! AWS Bedrock Converse API (`/model/{id}/converse`, `/converse-stream`).
//!
//! Auth: a Bedrock API key (`api_key` or `AWS_BEARER_TOKEN_BEDROCK`) is sent as a bearer token;
//! otherwise requests are SigV4-signed with `credentials.aws_access_key_id` /
//! `aws_secret_access_key` / `aws_session_token` or the standard `AWS_*` environment variables.

use std::{
    collections::HashMap,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use lv_http::SseEvent;
use lv_types::{
    Block, Choice, Conversation, EmbeddingOutput, EmbeddingRequest, ErrorKind, FinishReason, LvError, MediaSource,
    ModelOutput, OutputDelta, OutputSpec, RerankOutput, RerankRequest, Role, ToolChoice, TransformReport, Usage,
};
use serde_json::{Map, Value, json};

use crate::{
    HttpRequest, ProviderAdapter, StreamFormat, StreamParser, Target, anthropic::JSON_TOOL_NAME, errors, sigv4,
};

const DEFAULT_MAX_TOKENS: u32 = 4096;

#[derive(Debug, Default)]
pub struct BedrockAdapter {
    assume_role: crate::auth::AwsAssumeRole,
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

pub(crate) fn region(target: &Target) -> Result<String, LvError> {
    target.region.clone().or_else(|| env("AWS_REGION")).or_else(|| env("AWS_DEFAULT_REGION")).ok_or_else(|| {
        LvError::bad_request("bedrock deployments need `region` (or AWS_REGION)").with_provider("bedrock")
    })
}

fn now_secs() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

fn response_id() -> String {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    format!("bedrock-{nanos:x}")
}

/// The address and headers for a request to a Bedrock endpoint: the deployment's `api_base` if it
/// has one, else `default_base`. Signed with SigV4 for `bedrock`, or a Bedrock API key as a bearer
/// token. `path` is as sent (percent-encoded, with any query); the headers carry no content type.
pub(crate) fn signed_to(
    target: &Target,
    default_base: &str,
    method: &str,
    path: &str,
    body: &[u8],
) -> Result<(String, Vec<(String, String)>), LvError> {
    let region = region(target)?;
    let base = target.api_base.clone().unwrap_or_else(|| default_base.to_string());
    let base = base.trim_end_matches('/');
    let path = format!("/{}", path.trim_start_matches('/'));
    let (path_only, query) = path.split_once('?').unwrap_or((&path, ""));
    let own_pair = target.credential("aws_access_key_id").is_some();
    let mut headers = if let Some(key) = target
        .api_key
        .as_ref()
        .map(|k| k.expose().to_string())
        .or_else(|| env("AWS_BEARER_TOKEN_BEDROCK").filter(|_| !own_pair))
    {
        vec![("authorization".to_string(), format!("Bearer {key}"))]
    } else {
        let creds = crate::auth::static_aws_credentials(target).ok_or_else(|| {
            LvError::new(
                ErrorKind::Authentication,
                "no AWS credentials for bedrock: set credentials.aws_access_key_id/aws_secret_access_key, the AWS_* environment variables, or a Bedrock API key",
            )
            .with_provider("bedrock")
        })?;
        let host = base.split("://").nth(1).unwrap_or(base).split('/').next().unwrap_or_default();
        // A base address with a path of its own is part of what is signed.
        let prefix = base.split("://").nth(1).and_then(|r| r.find('/').map(|at| &r[at..])).unwrap_or("");
        sigv4::sign_request(
            method,
            host,
            &format!("{prefix}{path_only}"),
            query,
            body,
            &creds,
            &region,
            "bedrock",
            SystemTime::now(),
        )
    };
    headers.extend(target.headers.iter().map(|(k, v)| (k.to_lowercase(), v.clone())));
    Ok((format!("{base}{path}"), headers))
}

impl ProviderAdapter for BedrockAdapter {
    fn id(&self) -> &str {
        "bedrock"
    }

    fn pass_through(
        &self,
        target: &Target,
        method: &str,
        path: &str,
        body: &[u8],
    ) -> Result<(String, Vec<(String, String)>), LvError> {
        let region = region(target)?;
        signed_to(target, &format!("https://bedrock-runtime.{region}.amazonaws.com"), method, path, body)
    }

    fn embedding_batch_limit(&self, target: &Target) -> Option<usize> {
        crate::bedrock_retrieval::embedding_batch_limit(target)
    }

    fn build_embedding(&self, req: &EmbeddingRequest, target: &Target) -> Result<HttpRequest, LvError> {
        crate::bedrock_retrieval::build_embedding(self, req, target)
    }

    fn parse_embedding(&self, body: &Value, target: &Target) -> Result<EmbeddingOutput, LvError> {
        crate::bedrock_retrieval::parse_embedding(body, target)
    }

    fn build_rerank(&self, req: &RerankRequest, target: &Target) -> Result<HttpRequest, LvError> {
        crate::bedrock_retrieval::build_rerank(req, target)
    }

    fn parse_rerank(&self, body: &Value, req: &RerankRequest) -> Result<RerankOutput, LvError> {
        crate::bedrock_retrieval::parse_rerank(body, req)
    }

    fn stream_format(&self, _target: &Target) -> StreamFormat {
        StreamFormat::AwsEventStream
    }

    fn credential_source(&self) -> Option<&dyn crate::auth::CredentialSource> {
        Some(&self.assume_role)
    }

    fn build_chat(
        &self,
        conv: &Conversation,
        target: &Target,
        report: &mut TransformReport,
    ) -> Result<HttpRequest, LvError> {
        let region = region(target)?;
        let base = target.api_base.clone().unwrap_or_else(|| format!("https://bedrock-runtime.{region}.amazonaws.com"));
        let base = base.trim_end_matches('/');
        let action = if conv.stream { "converse-stream" } else { "converse" };
        // The request path encodes the model id once; the canonical path encodes it again (SigV4
        // rule for every service except S3).
        let path = format!("/model/{}/{action}", sigv4::uri_encode(&target.model, false));
        let body = encode_request(conv, &target.model, report);
        let mut headers = vec![("content-type".to_string(), "application/json".to_string())];
        // A deployment's own credentials come before anything in the environment.
        let own_pair = target.credential("aws_access_key_id").is_some();
        if let Some(key) = target
            .api_key
            .as_ref()
            .map(|k| k.expose().to_string())
            .or_else(|| env("AWS_BEARER_TOKEN_BEDROCK").filter(|_| !own_pair))
        {
            headers.push(("authorization".into(), format!("Bearer {key}")));
        } else {
            let creds = crate::auth::static_aws_credentials(target).ok_or_else(|| {
                LvError::new(
                    ErrorKind::Authentication,
                    "no AWS credentials for bedrock: set credentials.aws_access_key_id/aws_secret_access_key, the AWS_* environment variables, or a Bedrock API key",
                )
                .with_provider("bedrock")
            })?;
            let host = base.split("://").nth(1).unwrap_or(base).split('/').next().unwrap_or_default();
            let payload = serde_json::to_vec(&body).map_err(|e| LvError::internal(e.to_string()))?;
            headers = sigv4::sign_post(
                host,
                &sigv4::uri_encode(&path, true),
                &payload,
                &creds,
                &region,
                "bedrock",
                SystemTime::now(),
            );
        }
        headers.extend(target.headers.iter().map(|(k, v)| (k.to_lowercase(), v.clone())));
        Ok(HttpRequest { url: format!("{base}{path}"), headers, body })
    }

    fn parse_chat(&self, body: &Value, target: &Target) -> Result<ModelOutput, LvError> {
        let content = body
            .pointer("/output/message/content")
            .and_then(Value::as_array)
            .ok_or_else(|| LvError::internal("bedrock response has no output message").with_provider("bedrock"))?;
        let mut blocks = Vec::new();
        let mut json_emulated = false;
        for b in content {
            if let Some(t) = b.get("text").and_then(Value::as_str) {
                blocks.push(Block::text(t));
            } else if let Some(tu) = b.get("toolUse") {
                if tu["name"] == JSON_TOOL_NAME {
                    json_emulated = true;
                    blocks.push(Block::text(tu["input"].to_string()));
                } else {
                    blocks.push(Block::ToolCall {
                        id: tu["toolUseId"].as_str().unwrap_or_default().to_string(),
                        name: tu["name"].as_str().unwrap_or_default().to_string(),
                        arguments: tu.get("input").map(Value::to_string).unwrap_or_else(|| "{}".into()),
                    });
                }
            } else if let Some(rc) = b.get("reasoningContent") {
                if let Some(rt) = rc.get("reasoningText") {
                    blocks.push(Block::Thinking {
                        text: rt["text"].as_str().unwrap_or_default().to_string(),
                        signature: rt.get("signature").and_then(Value::as_str).map(String::from),
                        redacted: false,
                    });
                } else if let Some(data) = rc.get("redactedContent").and_then(Value::as_str) {
                    blocks.push(Block::Thinking { text: data.to_string(), signature: None, redacted: true });
                }
            } else {
                blocks.push(Block::Opaque { provider: "bedrock".into(), raw: b.clone() });
            }
        }
        let finish_reason = body.get("stopReason").and_then(Value::as_str).map(|r| stop_reason(r, json_emulated));
        Ok(ModelOutput {
            id: response_id(),
            model: target.model.clone(),
            created: now_secs(),
            choices: vec![Choice { index: 0, blocks, finish_reason }],
            usage: body.get("usage").map(parse_usage),
            ..Default::default()
        })
    }

    fn stream_parser(&self, _target: &Target) -> Box<dyn StreamParser> {
        Box::new(BedrockStreamParser::default())
    }

    fn classify_error(&self, status: u16, retry_after: Option<Duration>, body: &str) -> LvError {
        errors::from_openai_style("bedrock", status, retry_after, body)
    }

    fn media(
        &self,
        path: &str,
        body: &crate::exec::ForwardBody,
        target: &Target,
    ) -> Option<Result<crate::media::MediaFlow, LvError>> {
        (crate::media::MediaKind::of(path)? == crate::media::MediaKind::Image)
            .then(|| crate::bedrock_images::flow(self, body, target))
    }
}

fn stop_reason(r: &str, json_emulated: bool) -> FinishReason {
    match r {
        "tool_use" if json_emulated => FinishReason::Stop,
        "end_turn" | "stop_sequence" => FinishReason::Stop,
        "tool_use" => FinishReason::ToolCalls,
        "max_tokens" | "model_context_window_exceeded" => FinishReason::Length,
        "guardrail_intervened" | "content_filtered" => FinishReason::ContentFilter,
        other => FinishReason::Other(other.to_string()),
    }
}

fn parse_usage(u: &Value) -> Usage {
    let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
    let (input, read, write, output) =
        (n("inputTokens"), n("cacheReadInputTokens"), n("cacheWriteInputTokens"), n("outputTokens"));
    let prompt = input + read + write;
    Usage {
        prompt_tokens: prompt,
        completion_tokens: output,
        total_tokens: prompt + output,
        cache_read_tokens: read,
        cache_write_tokens: write,
        cache_write_1h_tokens: 0,
        reasoning_tokens: 0,
        estimated: false,
        ..Default::default()
    }
}

// ---------------------------------------------------------------------------------------------
// Request encoding
// ---------------------------------------------------------------------------------------------

pub fn encode_request(conv: &Conversation, model: &str, report: &mut TransformReport) -> Value {
    let mut system: Vec<Value> = Vec::new();
    for b in &conv.system {
        push_block(&mut system, b, report);
    }
    let mut messages: Vec<(&'static str, Vec<Value>)> = Vec::new();
    for turn in &conv.turns {
        let role = match turn.role {
            Role::System => {
                report.emulate("system_message_moved_to_top");
                for b in &turn.blocks {
                    push_block(&mut system, b, report);
                }
                continue;
            }
            Role::User | Role::Tool => "user",
            Role::Assistant => "assistant",
        };
        let mut content = Vec::new();
        for b in &turn.blocks {
            push_block(&mut content, b, report);
        }
        if content.is_empty() {
            continue;
        }
        match messages.last_mut() {
            Some((r, last)) if *r == role => last.extend(content),
            _ => messages.push((role, content)),
        }
    }

    let mut body = Map::new();
    body.insert(
        "messages".into(),
        Value::Array(messages.into_iter().map(|(role, content)| json!({"role": role, "content": content})).collect()),
    );
    if !system.is_empty() {
        body.insert("system".into(), Value::Array(system));
    }
    let g = &conv.generation;
    let mut inference = Map::new();
    inference.insert("maxTokens".into(), g.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS).into());
    if let Some(t) = g.temperature {
        inference.insert("temperature".into(), t.into());
    }
    if let Some(p) = g.top_p {
        inference.insert("topP".into(), p.into());
    }
    if !g.stop.is_empty() {
        inference.insert("stopSequences".into(), json!(g.stop));
    }
    body.insert("inferenceConfig".into(), Value::Object(inference));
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

    let mut extra = Map::new();
    if let Some(k) = g.top_k {
        extra.insert("top_k".into(), k.into());
    }
    if let Some(r) = &conv.reasoning {
        if model.contains("anthropic") {
            let budget = r.budget_tokens.unwrap_or(match r.effort.as_deref() {
                Some("minimal") | Some("low") => 1024,
                Some("medium") => 2048,
                _ => 4096,
            });
            if r.effort.as_deref() != Some("none") {
                extra.insert("thinking".into(), json!({"type": "enabled", "budget_tokens": budget}));
                let max = body["inferenceConfig"]["maxTokens"].as_u64().unwrap_or(0) as u32;
                if budget >= max {
                    body["inferenceConfig"]["maxTokens"] = (budget + DEFAULT_MAX_TOKENS).into();
                    report.emulate("max_tokens_raised_above_thinking_budget");
                }
            }
        } else {
            report.drop("reasoning");
        }
    }

    let mut tools: Vec<Value> = conv
        .tools
        .iter()
        .map(|t| {
            let mut spec = json!({"name": t.name, "inputSchema": {"json": t.parameters}});
            if let Some(d) = &t.description {
                spec["description"] = d.clone().into();
            }
            json!({"toolSpec": spec})
        })
        .collect();
    let mut tool_choice = match &conv.tool_choice {
        Some(ToolChoice::Auto) | None => None,
        Some(ToolChoice::Required) => Some(json!({"any": {}})),
        Some(ToolChoice::Tool(name)) => Some(json!({"tool": {"name": name}})),
        Some(ToolChoice::None) => {
            report.emulate("tool_choice_none_by_omitting_tools");
            tools.clear();
            None
        }
    };
    match &conv.output {
        OutputSpec::Text => {}
        OutputSpec::JsonObject => report.drop("response_format.json_object"),
        OutputSpec::JsonSchema { schema, .. } => {
            report.emulate("json_schema_via_forced_tool");
            tools.push(json!({"toolSpec": {"name": JSON_TOOL_NAME, "description": "Respond with JSON matching this schema.", "inputSchema": {"json": schema}}}));
            tool_choice = Some(json!({"tool": {"name": JSON_TOOL_NAME}}));
        }
    }
    if conv.parallel_tool_calls.is_some() {
        report.drop("parallel_tool_calls");
    }
    if !tools.is_empty() {
        let mut tc = json!({"tools": tools});
        if let Some(c) = tool_choice {
            tc["toolChoice"] = c;
        }
        body.insert("toolConfig".into(), tc);
    }
    if !extra.is_empty() {
        body.insert("additionalModelRequestFields".into(), Value::Object(extra));
    }
    for k in conv.extra_params.keys() {
        report.drop(k.clone());
    }
    if let Some(opts) = conv.provider_options("bedrock") {
        for (k, v) in opts {
            body.insert(k.clone(), v.clone());
        }
    }
    Value::Object(body)
}

fn image_format(media_type: &str) -> String {
    media_type.rsplit('/').next().unwrap_or("png").replace("jpg", "jpeg")
}

fn document_format(media_type: &str, filename: Option<&str>) -> String {
    match media_type {
        "application/pdf" => "pdf".into(),
        "text/csv" => "csv".into(),
        "text/html" => "html".into(),
        "text/markdown" => "md".into(),
        "text/plain" => "txt".into(),
        "application/msword" => "doc".into(),
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => "docx".into(),
        "application/vnd.ms-excel" => "xls".into(),
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => "xlsx".into(),
        _ => {
            filename.and_then(|f| f.rsplit_once('.')).map(|(_, ext)| ext.to_lowercase()).unwrap_or_else(|| "txt".into())
        }
    }
}

/// Bedrock document names allow only alphanumerics, whitespace, hyphens, parentheses and brackets.
fn document_name(filename: Option<&str>) -> String {
    let stem = filename.map(|f| f.rsplit_once('.').map(|(s, _)| s).unwrap_or(f)).unwrap_or("document");
    let clean: String =
        stem.chars().map(|c| if c.is_alphanumeric() || " -()[]".contains(c) { c } else { '-' }).collect();
    if clean.trim().is_empty() { "document".into() } else { clean }
}

fn push_block(out: &mut Vec<Value>, block: &Block, report: &mut TransformReport) {
    match block {
        Block::Text { text, cache_control } => {
            if !text.is_empty() {
                out.push(json!({"text": text}));
            }
            if cache_control.is_some() {
                out.push(json!({"cachePoint": {"type": "default"}}));
            }
        }
        Block::Image { source, .. } => match source {
            MediaSource::Base64 { media_type, data } => {
                out.push(json!({"image": {"format": image_format(media_type), "source": {"bytes": data}}}))
            }
            MediaSource::Url { url } if url.starts_with("s3://") => {
                let ext = url.rsplit('.').next().unwrap_or("png");
                out.push(json!({"image": {"format": image_format(ext), "source": {"s3Location": {"uri": url}}}}))
            }
            _ => report.drop("image.url"),
        },
        Block::Document { source, filename } => match source {
            MediaSource::Base64 { media_type, data } => out.push(json!({"document": {
                "format": document_format(media_type, filename.as_deref()),
                "name": document_name(filename.as_deref()),
                "source": {"bytes": data},
            }})),
            _ => report.drop("document.url"),
        },
        Block::Audio { .. } => report.drop("audio_input"),
        Block::Thinking { text, signature, redacted } => {
            if *redacted {
                out.push(json!({"reasoningContent": {"redactedContent": text}}));
            } else if let Some(sig) = signature {
                out.push(json!({"reasoningContent": {"reasoningText": {"text": text, "signature": sig}}}));
            } else {
                report.drop("unsigned_thinking_blocks");
            }
        }
        Block::ToolCall { id, name, arguments } => {
            let input: Value = serde_json::from_str(arguments).unwrap_or_else(|_| {
                report.drop("invalid_tool_call_arguments");
                json!({})
            });
            out.push(json!({"toolUse": {"toolUseId": id, "name": name, "input": input}}));
        }
        Block::ToolResult { tool_call_id, content, is_error } => {
            let mut inner = Vec::new();
            for b in content {
                match b {
                    Block::Text { text, .. } => inner.push(json!({"text": text})),
                    other => push_block(&mut inner, other, report),
                }
            }
            if inner.is_empty() {
                inner.push(json!({"text": ""}));
            }
            let mut tr = json!({"toolUseId": tool_call_id, "content": inner});
            if *is_error {
                tr["status"] = "error".into();
            }
            out.push(json!({"toolResult": tr}));
        }
        Block::Refusal { text } => out.push(json!({"text": text})),
        Block::Opaque { provider, raw } if provider == "bedrock" => out.push(raw.clone()),
        Block::Opaque { provider, .. } => report.drop(format!("opaque_block.{provider}")),
    }
}

// ---------------------------------------------------------------------------------------------
// Streaming
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
enum BlockKind {
    Tool(u32),
    JsonTool,
}

#[derive(Default)]
struct BedrockStreamParser {
    blocks: HashMap<u64, BlockKind>,
    next_tool: u32,
    json_emulated: bool,
}

fn exception_status(kind: &str) -> u16 {
    match kind {
        "throttlingException" => 429,
        "validationException" => 400,
        "accessDeniedException" => 403,
        "resourceNotFoundException" => 404,
        "modelTimeoutException" => 408,
        "serviceUnavailableException" | "modelNotReadyException" => 503,
        _ => 500,
    }
}

impl StreamParser for BedrockStreamParser {
    fn parse(&mut self, event: &SseEvent) -> Result<Option<Vec<OutputDelta>>, LvError> {
        let kind = event.event.as_deref().unwrap_or_default();
        if let Some(exc) = kind.strip_prefix("exception:") {
            return Err(errors::from_openai_style("bedrock", exception_status(exc), None, &event.data));
        }
        let data: Value = serde_json::from_str(&event.data).unwrap_or(Value::Null);
        let mut out = Vec::new();
        match kind {
            "messageStart" => {
                out.push(OutputDelta::Start { id: response_id(), model: String::new(), created: now_secs() })
            }
            "contentBlockStart" => {
                let index = data["contentBlockIndex"].as_u64().unwrap_or(0);
                if let Some(tu) = data.pointer("/start/toolUse") {
                    if tu["name"] == JSON_TOOL_NAME {
                        self.json_emulated = true;
                        self.blocks.insert(index, BlockKind::JsonTool);
                    } else {
                        let idx = self.next_tool;
                        self.next_tool += 1;
                        self.blocks.insert(index, BlockKind::Tool(idx));
                        out.push(OutputDelta::ToolCallStart {
                            choice: 0,
                            index: idx,
                            id: tu["toolUseId"].as_str().unwrap_or_default().to_string(),
                            name: tu["name"].as_str().unwrap_or_default().to_string(),
                        });
                    }
                }
            }
            "contentBlockDelta" => {
                let index = data["contentBlockIndex"].as_u64().unwrap_or(0);
                let delta = &data["delta"];
                if let Some(t) = delta.get("text").and_then(Value::as_str) {
                    out.push(OutputDelta::Text { choice: 0, text: t.to_string() });
                } else if let Some(input) = delta.pointer("/toolUse/input").and_then(Value::as_str) {
                    match self.blocks.get(&index) {
                        Some(BlockKind::Tool(idx)) => out.push(OutputDelta::ToolCallArguments {
                            choice: 0,
                            index: *idx,
                            fragment: input.to_string(),
                        }),
                        Some(BlockKind::JsonTool) => out.push(OutputDelta::Text { choice: 0, text: input.to_string() }),
                        None => {}
                    }
                } else if let Some(rc) = delta.get("reasoningContent") {
                    if let Some(t) = rc.get("text").and_then(Value::as_str) {
                        out.push(OutputDelta::Thinking { choice: 0, text: t.to_string() });
                    }
                    if let Some(s) = rc.get("signature").and_then(Value::as_str) {
                        out.push(OutputDelta::ThinkingSignature { choice: 0, signature: s.to_string() });
                    }
                }
            }
            "messageStop" => {
                if let Some(r) = data["stopReason"].as_str() {
                    out.push(OutputDelta::Finish { choice: 0, reason: stop_reason(r, self.json_emulated) });
                }
            }
            "metadata" => {
                if let Some(u) = data.get("usage") {
                    out.push(OutputDelta::Usage { usage: parse_usage(u) });
                }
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

    fn target() -> Target {
        let mut t = Target {
            provider: "bedrock".into(),
            model: "anthropic.claude-3-5-sonnet-20240620-v1:0".into(),
            region: Some("us-west-2".into()),
            ..Default::default()
        };
        t.credentials.insert("aws_access_key_id".into(), Secret::new("AKIDTEST"));
        t.credentials.insert("aws_secret_access_key".into(), Secret::new("secret"));
        t
    }

    #[test]
    fn signs_and_encodes_model_id_in_path() {
        let conv = decode_request(json!({"model": "x", "messages": [{"role": "user", "content": "hi"}]})).unwrap();
        let req = BedrockAdapter::default().build_chat(&conv, &target(), &mut TransformReport::default()).unwrap();
        assert_eq!(
            req.url,
            "https://bedrock-runtime.us-west-2.amazonaws.com/model/anthropic.claude-3-5-sonnet-20240620-v1%3A0/converse"
        );
        let auth = &req.headers.iter().find(|(k, _)| k == "authorization").unwrap().1;
        assert!(auth.starts_with("AWS4-HMAC-SHA256 Credential=AKIDTEST/"));
        assert!(auth.contains("/us-west-2/bedrock/aws4_request"));
        assert!(req.headers.iter().any(|(k, _)| k == "x-amz-date"));
    }

    #[test]
    fn bearer_api_key_skips_signing() {
        let mut t = target();
        t.api_key = Some(Secret::new("bedrock-key"));
        let conv =
            decode_request(json!({"model": "x", "stream": true, "messages": [{"role": "user", "content": "hi"}]}))
                .unwrap();
        let req = BedrockAdapter::default().build_chat(&conv, &t, &mut TransformReport::default()).unwrap();
        assert!(req.url.ends_with("/converse-stream"));
        assert!(req.headers.contains(&("authorization".into(), "Bearer bedrock-key".into())));
    }

    #[test]
    fn missing_region_or_credentials_are_reported() {
        let conv = decode_request(json!({"model": "x", "messages": [{"role": "user", "content": "hi"}]})).unwrap();
        if std::env::var("AWS_REGION").is_err() && std::env::var("AWS_DEFAULT_REGION").is_err() {
            let t = Target { region: None, ..target() };
            assert!(
                BedrockAdapter::default()
                    .build_chat(&conv, &t, &mut TransformReport::default())
                    .unwrap_err()
                    .message
                    .contains("region")
            );
        }
        if std::env::var("AWS_ACCESS_KEY_ID").is_err() && std::env::var("AWS_BEARER_TOKEN_BEDROCK").is_err() {
            let t = Target { credentials: Default::default(), ..target() };
            let err = BedrockAdapter::default().build_chat(&conv, &t, &mut TransformReport::default()).unwrap_err();
            assert_eq!(err.kind, ErrorKind::Authentication);
        }
    }

    #[test]
    fn encodes_converse_body() {
        let conv = decode_request(json!({
            "model": "x",
            "messages": [
                {"role": "system", "content": [{"type": "text", "text": "sys", "cache_control": {"type": "ephemeral"}}]},
                {"role": "user", "content": [{"type": "text", "text": "see"}, {"type": "image_url", "image_url": {"url": "data:image/jpg;base64,QQ=="}}]},
                {"role": "assistant", "content": null, "tool_calls": [{"id": "t1", "type": "function", "function": {"name": "f", "arguments": "{\"a\":1}"}}]},
                {"role": "tool", "tool_call_id": "t1", "content": "res"}
            ],
            "max_tokens": 100, "temperature": 0.2, "top_k": 5, "stop": ["X"], "seed": 1,
            "tools": [{"type": "function", "function": {"name": "f", "description": "d", "parameters": {"type": "object"}}}],
            "tool_choice": "required"
        }))
        .unwrap();
        let mut report = TransformReport::default();
        let body = encode_request(&conv, "anthropic.claude", &mut report);
        assert_eq!(body["system"], json!([{"text": "sys"}, {"cachePoint": {"type": "default"}}]));
        assert_eq!(
            body["messages"][0]["content"][1],
            json!({"image": {"format": "jpeg", "source": {"bytes": "QQ=="}}})
        );
        assert_eq!(
            body["messages"][1]["content"][0]["toolUse"],
            json!({"toolUseId": "t1", "name": "f", "input": {"a": 1}})
        );
        assert_eq!(body["messages"][2]["content"][0]["toolResult"]["content"], json!([{"text": "res"}]));
        assert_eq!(body["inferenceConfig"], json!({"maxTokens": 100, "temperature": 0.2, "stopSequences": ["X"]}));
        assert_eq!(body["additionalModelRequestFields"]["top_k"], 5);
        assert_eq!(body["toolConfig"]["toolChoice"], json!({"any": {}}));
        assert_eq!(body["toolConfig"]["tools"][0]["toolSpec"]["inputSchema"]["json"], json!({"type": "object"}));
        assert_eq!(report.dropped, vec!["seed"]);
    }

    #[test]
    fn parses_converse_response() {
        let out = BedrockAdapter::default()
            .parse_chat(
                &json!({
                    "output": {"message": {"role": "assistant", "content": [
                        {"reasoningContent": {"reasoningText": {"text": "hm", "signature": "s"}}},
                        {"text": "ok"},
                        {"toolUse": {"toolUseId": "t1", "name": "f", "input": {"a": 1}}}
                    ]}},
                    "stopReason": "tool_use",
                    "usage": {"inputTokens": 10, "outputTokens": 4, "totalTokens": 34, "cacheReadInputTokens": 20}
                }),
                &target(),
            )
            .unwrap();
        let c = &out.choices[0];
        assert_eq!(c.finish_reason, Some(FinishReason::ToolCalls));
        assert!(matches!(&c.blocks[0], Block::Thinking { signature: Some(s), .. } if s == "s"));
        assert!(matches!(&c.blocks[2], Block::ToolCall { arguments, .. } if arguments == r#"{"a":1}"#));
        let u = out.usage.unwrap();
        assert_eq!((u.prompt_tokens, u.completion_tokens, u.cache_read_tokens), (30, 4, 20));
    }

    #[test]
    fn stream_events_and_exceptions() {
        let mut p = BedrockStreamParser::default();
        let ev = |name: &str, data: Value| SseEvent { event: Some(name.into()), data: data.to_string(), id: None };
        let mut deltas = Vec::new();
        for e in [
            ev("messageStart", json!({"role": "assistant"})),
            ev("contentBlockDelta", json!({"contentBlockIndex": 0, "delta": {"text": "Hi"}})),
            ev(
                "contentBlockStart",
                json!({"contentBlockIndex": 1, "start": {"toolUse": {"toolUseId": "t1", "name": "f"}}}),
            ),
            ev("contentBlockDelta", json!({"contentBlockIndex": 1, "delta": {"toolUse": {"input": "{\"a\":1}"}}})),
            ev("messageStop", json!({"stopReason": "tool_use"})),
            ev("metadata", json!({"usage": {"inputTokens": 3, "outputTokens": 2, "totalTokens": 5}})),
        ] {
            deltas.extend(p.parse(&e).unwrap().unwrap());
        }
        assert!(matches!(deltas[0], OutputDelta::Start { .. }));
        assert_eq!(deltas[1], OutputDelta::Text { choice: 0, text: "Hi".into() });
        assert_eq!(deltas[2], OutputDelta::ToolCallStart { choice: 0, index: 0, id: "t1".into(), name: "f".into() });
        assert_eq!(deltas[3], OutputDelta::ToolCallArguments { choice: 0, index: 0, fragment: "{\"a\":1}".into() });
        assert_eq!(deltas[4], OutputDelta::Finish { choice: 0, reason: FinishReason::ToolCalls });
        assert!(matches!(deltas[5], OutputDelta::Usage { usage } if usage.total_tokens == 5));
        let err = p.parse(&ev("exception:throttlingException", json!({"message": "slow down"}))).unwrap_err();
        assert_eq!(err.kind, ErrorKind::RateLimit);
        assert_eq!(err.message, "slow down");
    }
}
