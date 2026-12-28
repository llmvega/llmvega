//! Cohere API v2: `/v2/chat`, `/v2/rerank`, `/v2/embed`.

use std::time::Duration;

use lv_http::SseEvent;
use lv_types::{
    Block, Choice, Conversation, EmbeddingInput, EmbeddingOutput, EmbeddingRequest, EmbeddingVector, ErrorKind,
    FinishReason, LvError, ModelOutput, OutputDelta, OutputSpec, RerankOutput, RerankRequest, RerankResult, Role,
    ToolChoice, TransformReport, Usage,
};
use serde_json::{Map, Value, json};

use crate::{HttpRequest, ProviderAdapter, StreamParser, Target, errors, join_url, resolve_api_key};

const DEFAULT_BASE: &str = "https://api.cohere.com";

#[derive(Debug, Clone, Default)]
pub struct CohereAdapter;

impl CohereAdapter {
    fn url(&self, target: &Target, path: &str) -> String {
        join_url(target.api_base.as_deref().unwrap_or(DEFAULT_BASE), path)
    }

    fn headers(&self, target: &Target) -> Result<Vec<(String, String)>, LvError> {
        let key = resolve_api_key(target, Some("COHERE_API_KEY")).ok_or_else(|| {
            LvError::new(ErrorKind::Authentication, "no API key for provider `cohere`: set `api_key` or COHERE_API_KEY")
                .with_provider("cohere")
        })?;
        let mut h = vec![
            ("content-type".to_string(), "application/json".to_string()),
            ("authorization".to_string(), format!("Bearer {key}")),
        ];
        h.extend(target.headers.iter().map(|(k, v)| (k.to_lowercase(), v.clone())));
        Ok(h)
    }
}

fn text_of(blocks: &[Block]) -> String {
    blocks
        .iter()
        .filter_map(|b| match b {
            Block::Text { text, .. } | Block::Refusal { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

fn content(blocks: &[Block], report: &mut TransformReport) -> Value {
    let has_images = blocks.iter().any(|b| matches!(b, Block::Image { .. }));
    if !has_images {
        for b in blocks {
            if !matches!(
                b,
                Block::Text { .. }
                    | Block::Refusal { .. }
                    | Block::ToolCall { .. }
                    | Block::ToolResult { .. }
                    | Block::Thinking { .. }
            ) {
                report.drop("non_text_content");
            }
        }
        return Value::String(text_of(blocks));
    }
    let parts: Vec<Value> = blocks
        .iter()
        .filter_map(|b| match b {
            Block::Text { text, .. } => Some(json!({"type": "text", "text": text})),
            Block::Image { source, .. } => {
                source.to_url().map(|u| json!({"type": "image_url", "image_url": {"url": u}}))
            }
            _ => None,
        })
        .collect();
    Value::Array(parts)
}

pub fn encode_request(conv: &Conversation, model: &str, report: &mut TransformReport) -> Value {
    let mut messages = Vec::new();
    if !conv.system.is_empty() {
        messages.push(json!({"role": "system", "content": text_of(&conv.system)}));
    }
    for turn in &conv.turns {
        match turn.role {
            Role::System => messages.push(json!({"role": "system", "content": text_of(&turn.blocks)})),
            Role::User => messages.push(json!({"role": "user", "content": content(&turn.blocks, report)})),
            Role::Assistant => {
                let calls: Vec<Value> = turn
                    .blocks
                    .iter()
                    .filter_map(|b| match b {
                        Block::ToolCall { id, name, arguments } => Some(
                            json!({"id": id, "type": "function", "function": {"name": name, "arguments": arguments}}),
                        ),
                        _ => None,
                    })
                    .collect();
                if turn.blocks.iter().any(|b| matches!(b, Block::Thinking { .. })) {
                    report.drop("thinking_blocks");
                }
                let mut m = json!({"role": "assistant"});
                let text = text_of(&turn.blocks);
                if !text.is_empty() {
                    m["content"] = text.into();
                }
                if !calls.is_empty() {
                    m["tool_calls"] = Value::Array(calls);
                }
                messages.push(m);
            }
            Role::Tool => {
                for b in &turn.blocks {
                    if let Block::ToolResult { tool_call_id, content, .. } = b {
                        messages
                            .push(json!({"role": "tool", "tool_call_id": tool_call_id, "content": text_of(content)}));
                    }
                }
            }
        }
    }
    let mut body = Map::new();
    body.insert("model".into(), model.into());
    body.insert("messages".into(), Value::Array(messages));
    let g = &conv.generation;
    let mut put = |k: &str, v: Option<Value>| {
        if let Some(v) = v {
            body.insert(k.into(), v);
        }
    };
    put("max_tokens", g.max_tokens.map(Into::into));
    put("temperature", g.temperature.map(Into::into));
    put("p", g.top_p.map(Into::into));
    put("k", g.top_k.map(Into::into));
    put("seed", g.seed.map(Into::into));
    put("presence_penalty", g.presence_penalty.map(Into::into));
    put("frequency_penalty", g.frequency_penalty.map(Into::into));
    put("logprobs", g.logprobs.map(Into::into));
    if !g.stop.is_empty() {
        body.insert("stop_sequences".into(), json!(g.stop));
    }
    if g.n.is_some_and(|n| n > 1) {
        report.drop("n");
    }
    if g.logit_bias.is_some() {
        report.drop("logit_bias");
    }
    if !conv.tools.is_empty() {
        let tools: Vec<Value> = conv
            .tools
            .iter()
            .map(|t| json!({"type": "function", "function": {"name": t.name, "description": t.description.clone().unwrap_or_default(), "parameters": t.parameters}}))
            .collect();
        body.insert("tools".into(), Value::Array(tools));
    }
    match &conv.tool_choice {
        Some(ToolChoice::Required) => {
            body.insert("tool_choice".into(), "REQUIRED".into());
        }
        Some(ToolChoice::None) => {
            body.insert("tool_choice".into(), "NONE".into());
        }
        Some(ToolChoice::Tool(_)) => {
            report.emulate("tool_choice_function_as_required");
            body.insert("tool_choice".into(), "REQUIRED".into());
        }
        Some(ToolChoice::Auto) | None => {}
    }
    match &conv.output {
        OutputSpec::Text => {}
        OutputSpec::JsonObject => {
            body.insert("response_format".into(), json!({"type": "json_object"}));
        }
        OutputSpec::JsonSchema { schema, .. } => {
            body.insert("response_format".into(), json!({"type": "json_object", "json_schema": schema}));
        }
    }
    if let Some(r) = &conv.reasoning {
        match (r.budget_tokens, r.effort.as_deref()) {
            (_, Some("none")) => {
                body.insert("thinking".into(), json!({"type": "disabled"}));
            }
            (Some(b), _) => {
                body.insert("thinking".into(), json!({"type": "enabled", "token_budget": b}));
            }
            (None, Some(_)) => {
                body.insert("thinking".into(), json!({"type": "enabled"}));
            }
            (None, None) => {}
        }
    }
    if conv.stream {
        body.insert("stream".into(), true.into());
    }
    for k in conv.extra_params.keys() {
        report.drop(k.clone());
    }
    if let Some(opts) = conv.provider_options("cohere") {
        for (k, v) in opts {
            body.insert(k.clone(), v.clone());
        }
    }
    Value::Object(body)
}

fn parse_finish(r: &str) -> FinishReason {
    match r {
        "COMPLETE" | "STOP_SEQUENCE" => FinishReason::Stop,
        "MAX_TOKENS" => FinishReason::Length,
        "TOOL_CALL" => FinishReason::ToolCalls,
        other => FinishReason::Other(other.to_lowercase()),
    }
}

fn parse_usage(u: &Value) -> Usage {
    // `tokens` counts what the model processed; `billed_units` what is charged. Accounting uses
    // billed units when present.
    let src =
        u.get("billed_units").filter(|b| b.get("input_tokens").is_some()).or_else(|| u.get("tokens")).unwrap_or(u);
    let n = |k: &str| src.get(k).and_then(Value::as_f64).unwrap_or(0.0) as u64;
    Usage::new(n("input_tokens"), n("output_tokens"))
}

impl ProviderAdapter for CohereAdapter {
    fn id(&self) -> &str {
        "cohere"
    }

    fn pass_through(
        &self,
        target: &Target,
        _method: &str,
        path: &str,
        _body: &[u8],
    ) -> Result<(String, Vec<(String, String)>), LvError> {
        Ok((self.url(target, path), crate::without_content_type(self.headers(target)?)))
    }

    fn build_chat(
        &self,
        conv: &Conversation,
        target: &Target,
        report: &mut TransformReport,
    ) -> Result<HttpRequest, LvError> {
        Ok(HttpRequest {
            url: self.url(target, "v2/chat"),
            headers: self.headers(target)?,
            body: encode_request(conv, &target.model, report),
        })
    }

    fn parse_chat(&self, body: &Value, target: &Target) -> Result<ModelOutput, LvError> {
        let msg = body
            .get("message")
            .ok_or_else(|| LvError::internal("cohere response has no `message`").with_provider("cohere"))?;
        let mut blocks = Vec::new();
        for c in msg.get("content").and_then(Value::as_array).into_iter().flatten() {
            match c["type"].as_str() {
                Some("text") => blocks.push(Block::text(c["text"].as_str().unwrap_or_default())),
                Some("thinking") => blocks.push(Block::Thinking {
                    text: c["thinking"].as_str().unwrap_or_default().to_string(),
                    signature: None,
                    redacted: false,
                }),
                _ => blocks.push(Block::Opaque { provider: "cohere".into(), raw: c.clone() }),
            }
        }
        for tc in msg.get("tool_calls").and_then(Value::as_array).into_iter().flatten() {
            blocks.push(Block::ToolCall {
                id: tc["id"].as_str().unwrap_or_default().to_string(),
                name: tc["function"]["name"].as_str().unwrap_or_default().to_string(),
                arguments: tc["function"]["arguments"].as_str().unwrap_or("{}").to_string(),
            });
        }
        let mut out = ModelOutput {
            id: body["id"].as_str().unwrap_or_default().to_string(),
            model: target.model.clone(),
            created: now(),
            choices: vec![Choice {
                index: 0,
                blocks,
                finish_reason: body.get("finish_reason").and_then(Value::as_str).map(parse_finish),
            }],
            usage: body.get("usage").map(parse_usage),
            ..Default::default()
        };
        if let Some(c) = msg.get("citations") {
            out.provider_fields.insert("citations".into(), c.clone());
        }
        Ok(out)
    }

    fn stream_parser(&self, _target: &Target) -> Box<dyn StreamParser> {
        Box::new(CohereStreamParser::default())
    }

    fn classify_error(&self, status: u16, retry_after: Option<Duration>, body: &str) -> LvError {
        errors::from_openai_style("cohere", status, retry_after, body)
    }

    fn build_embedding(&self, req: &EmbeddingRequest, target: &Target) -> Result<HttpRequest, LvError> {
        let texts: Vec<String> = req
            .inputs
            .iter()
            .map(|i| match i {
                EmbeddingInput::Text(t) => Ok(t.clone()),
                EmbeddingInput::Tokens(_) => {
                    Err(LvError::bad_request("cohere embeddings accept text input only").with_param("input"))
                }
            })
            .collect::<Result<_, _>>()?;
        let input_type = req.extra_params.get("input_type").and_then(Value::as_str).unwrap_or("search_document");
        let mut body =
            json!({"model": target.model, "texts": texts, "input_type": input_type, "embedding_types": ["float"]});
        if let Some(d) = req.dimensions {
            body["output_dimension"] = d.into();
        }
        Ok(HttpRequest { url: self.url(target, "v2/embed"), headers: self.headers(target)?, body })
    }

    fn parse_embedding(&self, body: &Value, target: &Target) -> Result<EmbeddingOutput, LvError> {
        let floats = body.pointer("/embeddings/float").and_then(Value::as_array).ok_or_else(|| {
            LvError::internal("cohere embed response has no float embeddings").with_provider("cohere")
        })?;
        Ok(EmbeddingOutput {
            model: target.model.clone(),
            data: floats
                .iter()
                .map(|v| {
                    EmbeddingVector::Float(
                        v.as_array()
                            .map(|a| a.iter().filter_map(Value::as_f64).map(|f| f as f32).collect())
                            .unwrap_or_default(),
                    )
                })
                .collect(),
            usage: body
                .pointer("/meta/billed_units")
                .map(|b| Usage::new(b["input_tokens"].as_f64().unwrap_or(0.0) as u64, 0))
                .unwrap_or_default(),
        })
    }

    fn build_rerank(&self, req: &RerankRequest, target: &Target) -> Result<HttpRequest, LvError> {
        let mut body = json!({"model": target.model, "query": req.query, "documents": req.documents});
        if let Some(n) = req.top_n {
            body["top_n"] = n.into();
        }
        if let Some(m) = req.max_tokens_per_doc {
            body["max_tokens_per_doc"] = m.into();
        }
        Ok(HttpRequest { url: self.url(target, "v2/rerank"), headers: self.headers(target)?, body })
    }

    fn parse_rerank(&self, body: &Value, _req: &RerankRequest) -> Result<RerankOutput, LvError> {
        let results = body
            .get("results")
            .and_then(Value::as_array)
            .ok_or_else(|| LvError::internal("cohere rerank response has no `results`").with_provider("cohere"))?;
        let mut results: Vec<RerankResult> = results
            .iter()
            .map(|r| RerankResult {
                index: r["index"].as_u64().unwrap_or(0) as u32,
                relevance_score: r["relevance_score"].as_f64().unwrap_or(0.0),
            })
            .collect();
        results.sort_by(|a, b| b.relevance_score.total_cmp(&a.relevance_score));
        Ok(RerankOutput {
            id: body["id"].as_str().unwrap_or_default().to_string(),
            results,
            search_units: body.pointer("/meta/billed_units/search_units").and_then(Value::as_f64).map(|v| v as u64),
            input_tokens: None,
        })
    }
}

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

#[derive(Default)]
struct CohereStreamParser {
    tool_index: u32,
}

impl StreamParser for CohereStreamParser {
    fn parse(&mut self, event: &SseEvent) -> Result<Option<Vec<OutputDelta>>, LvError> {
        if event.data.trim().is_empty() {
            return Ok(Some(vec![]));
        }
        let data: Value = serde_json::from_str(&event.data).map_err(|e| {
            LvError::new(ErrorKind::ApiConnection, format!("malformed stream event: {e}")).with_provider("cohere")
        })?;
        let mut out = Vec::new();
        match data["type"].as_str().or(event.event.as_deref()) {
            Some("message-start") => out.push(OutputDelta::Start {
                id: data["id"].as_str().unwrap_or_default().to_string(),
                model: String::new(),
                created: now(),
            }),
            Some("content-delta") => {
                let c = &data["delta"]["message"]["content"];
                if let Some(t) = c.get("text").and_then(Value::as_str) {
                    out.push(OutputDelta::Text { choice: 0, text: t.to_string() });
                } else if let Some(t) = c.get("thinking").and_then(Value::as_str) {
                    out.push(OutputDelta::Thinking { choice: 0, text: t.to_string() });
                }
            }
            Some("tool-call-start") => {
                let tc = &data["delta"]["message"]["tool_calls"];
                self.tool_index = data["index"].as_u64().unwrap_or(self.tool_index as u64) as u32;
                out.push(OutputDelta::ToolCallStart {
                    choice: 0,
                    index: self.tool_index,
                    id: tc["id"].as_str().unwrap_or_default().to_string(),
                    name: tc["function"]["name"].as_str().unwrap_or_default().to_string(),
                });
                if let Some(a) = tc["function"]["arguments"].as_str().filter(|a| !a.is_empty()) {
                    out.push(OutputDelta::ToolCallArguments {
                        choice: 0,
                        index: self.tool_index,
                        fragment: a.to_string(),
                    });
                }
            }
            Some("tool-call-delta") => {
                if let Some(a) = data["delta"]["message"]["tool_calls"]["function"]["arguments"].as_str() {
                    let index = data["index"].as_u64().unwrap_or(self.tool_index as u64) as u32;
                    out.push(OutputDelta::ToolCallArguments { choice: 0, index, fragment: a.to_string() });
                }
            }
            Some("message-end") => {
                let d = &data["delta"];
                if let Some(r) = d["finish_reason"].as_str() {
                    out.push(OutputDelta::Finish { choice: 0, reason: parse_finish(r) });
                }
                if let Some(u) = d.get("usage") {
                    out.push(OutputDelta::Usage { usage: parse_usage(u) });
                }
                return Ok(Some(out));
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
        Target {
            provider: "cohere".into(),
            model: "command-a".into(),
            api_key: Some(Secret::new("co-key")),
            ..Default::default()
        }
    }

    #[test]
    fn encodes_chat() {
        let conv = decode_request(json!({
            "model": "x",
            "messages": [
                {"role": "system", "content": "sys"},
                {"role": "user", "content": "q"},
                {"role": "assistant", "content": null, "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "f", "arguments": "{}"}}]},
                {"role": "tool", "tool_call_id": "c1", "content": "r"}
            ],
            "top_p": 0.9, "top_k": 3, "max_tokens": 9,
            "tools": [{"type": "function", "function": {"name": "f", "parameters": {"type": "object"}}}],
            "tool_choice": "required"
        }))
        .unwrap();
        let req = CohereAdapter.build_chat(&conv, &target(), &mut TransformReport::default()).unwrap();
        assert_eq!(req.url, "https://api.cohere.com/v2/chat");
        let b = &req.body;
        assert_eq!(b["messages"][0], json!({"role": "system", "content": "sys"}));
        assert_eq!(b["messages"][2]["tool_calls"][0]["function"]["name"], "f");
        assert_eq!(b["messages"][3], json!({"role": "tool", "tool_call_id": "c1", "content": "r"}));
        assert_eq!((b["p"].clone(), b["k"].clone(), b["max_tokens"].clone()), (json!(0.9), json!(3), json!(9)));
        assert_eq!(b["tool_choice"], "REQUIRED");
    }

    #[test]
    fn parses_chat_and_rerank() {
        let out = CohereAdapter
            .parse_chat(
                &json!({"id": "x", "finish_reason": "TOOL_CALL", "message": {"role": "assistant",
                    "content": [{"type": "text", "text": "hi"}],
                    "tool_calls": [{"id": "t", "type": "function", "function": {"name": "f", "arguments": "{\"a\":1}"}}]},
                    "usage": {"billed_units": {"input_tokens": 5, "output_tokens": 2}, "tokens": {"input_tokens": 50, "output_tokens": 2}}}),
                &target(),
            )
            .unwrap();
        assert_eq!(out.choices[0].finish_reason, Some(FinishReason::ToolCalls));
        assert_eq!(out.usage.unwrap().prompt_tokens, 5, "billed units take precedence");
        let rr = CohereAdapter
            .parse_rerank(
                &json!({"id": "r", "results": [{"index": 0, "relevance_score": 0.1}, {"index": 1, "relevance_score": 0.9}], "meta": {"billed_units": {"search_units": 1}}}),
                &RerankRequest::default(),
            )
            .unwrap();
        assert_eq!(rr.results[0].index, 1);
        assert_eq!(rr.search_units, Some(1));
    }

    #[test]
    fn stream_events() {
        let mut p = CohereStreamParser::default();
        let ev = |v: Value| SseEvent { data: v.to_string(), ..Default::default() };
        let mut d = Vec::new();
        for e in [
            json!({"type": "message-start", "id": "m1"}),
            json!({"type": "content-delta", "index": 0, "delta": {"message": {"content": {"text": "Hi"}}}}),
            json!({"type": "tool-call-start", "index": 0, "delta": {"message": {"tool_calls": {"id": "t1", "type": "function", "function": {"name": "f", "arguments": ""}}}}}),
            json!({"type": "tool-call-delta", "index": 0, "delta": {"message": {"tool_calls": {"function": {"arguments": "{}"}}}}}),
            json!({"type": "message-end", "delta": {"finish_reason": "TOOL_CALL", "usage": {"billed_units": {"input_tokens": 3, "output_tokens": 4}}}}),
        ] {
            d.extend(p.parse(&ev(e)).unwrap().unwrap());
        }
        assert_eq!(d[1], OutputDelta::Text { choice: 0, text: "Hi".into() });
        assert!(matches!(&d[2], OutputDelta::ToolCallStart { name, .. } if name == "f"));
        assert_eq!(d[3], OutputDelta::ToolCallArguments { choice: 0, index: 0, fragment: "{}".into() });
        assert_eq!(d[4], OutputDelta::Finish { choice: 0, reason: FinishReason::ToolCalls });
        assert!(matches!(d[5], OutputDelta::Usage { usage } if usage.total_tokens == 7));
    }
}
