//! Mock endpoints for Azure OpenAI, Gemini, Bedrock, Cohere and Ollama. Same directives and echo
//! behaviour as the OpenAI/Anthropic mocks.

use std::{sync::Arc, time::Duration};

use axum::{
    Json,
    body::Body,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use bytes::Bytes;
use serde_json::{Value, json};

use super::{MockState, content_text, directives, embed_text, failure_for, openai_chat, openai_embeddings, words};

fn last_text(messages: &[Value], role: &str, text_of: impl Fn(&Value) -> String) -> String {
    messages.iter().rev().find(|m| m["role"] == role).map(text_of).unwrap_or_default()
}

fn json_error(status: u16, body: Value) -> Response {
    (StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR), Json(body)).into_response()
}

async fn delay(ms: Option<u64>) {
    if let Some(ms) = ms {
        tokio::time::sleep(Duration::from_millis(ms)).await;
    }
}

fn stream_body(chunks: Vec<Bytes>, drip_ms: u64, content_type: &'static str) -> Response {
    let s = async_stream::stream! {
        for c in chunks {
            yield Ok::<Bytes, std::io::Error>(c);
            tokio::time::sleep(Duration::from_millis(drip_ms)).await;
        }
    };
    Response::builder().header(header::CONTENT_TYPE, content_type).body(Body::from_stream(s)).unwrap()
}

fn reply_words(reply: &str) -> Vec<String> {
    let ws: Vec<&str> = reply.split(' ').collect();
    ws.iter().enumerate().map(|(i, w)| if i + 1 < ws.len() { format!("{w} ") } else { w.to_string() }).collect()
}

// ---------------------------------------------------------------------------------------------
// Azure OpenAI: /openai/deployments/{deployment}/chat/completions?api-version=…
// ---------------------------------------------------------------------------------------------

#[derive(serde::Deserialize)]
pub(crate) struct AzureQuery {
    #[serde(rename = "api-version")]
    api_version: Option<String>,
}

fn azure_forward(state: &MockState, headers: &HeaderMap, q: &AzureQuery) -> Result<HeaderMap, Box<Response>> {
    if q.api_version.is_none() {
        return Err(Box::new(json_error(404, json!({"error": {"code": "404", "message": "Resource not found"}}))));
    }
    let entra = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) == Some("Bearer azure-ad-mock");
    if !entra && headers.get("api-key").and_then(|v| v.to_str().ok()) != Some(state.api_key.as_str()) {
        return Err(Box::new(json_error(
            401,
            json!({"error": {"code": "401", "message": "Access denied due to invalid subscription key"}}),
        )));
    }
    let mut h = headers.clone();
    h.insert(header::AUTHORIZATION, format!("Bearer {}", state.api_key).parse().unwrap());
    Ok(h)
}

pub(crate) async fn azure_chat(
    State(state): State<Arc<MockState>>,
    Path(deployment): Path<String>,
    Query(q): Query<AzureQuery>,
    headers: HeaderMap,
    Json(mut body): Json<Value>,
) -> Response {
    match azure_forward(&state, &headers, &q) {
        Ok(h) => {
            body["model"] = deployment.into();
            openai_chat(State(state), h, Json(body)).await
        }
        Err(r) => *r,
    }
}

pub(crate) async fn azure_embeddings(
    State(state): State<Arc<MockState>>,
    Path(deployment): Path<String>,
    Query(q): Query<AzureQuery>,
    headers: HeaderMap,
    Json(mut body): Json<Value>,
) -> Response {
    match azure_forward(&state, &headers, &q) {
        Ok(h) => {
            body["model"] = deployment.into();
            openai_embeddings(State(state), h, Json(body)).await
        }
        Err(r) => *r,
    }
}

// ---------------------------------------------------------------------------------------------
// Gemini: /v1beta/models/{model}:{action}
// ---------------------------------------------------------------------------------------------

fn gemini_error(status: u16, message: &str) -> Response {
    let st = match status {
        400 => "INVALID_ARGUMENT",
        401 => "UNAUTHENTICATED",
        403 => "PERMISSION_DENIED",
        404 => "NOT_FOUND",
        429 => "RESOURCE_EXHAUSTED",
        503 => "UNAVAILABLE",
        _ => "INTERNAL",
    };
    let message = if message.contains("context length") {
        "The input token count exceeds the maximum number of tokens allowed"
    } else {
        message
    };
    json_error(status, json!({"error": {"code": status, "message": message, "status": st}}))
}

fn gemini_text(c: &Value) -> String {
    c["parts"]
        .as_array()
        .map(|ps| ps.iter().filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join(" "))
        .unwrap_or_default()
}

pub async fn gemini(
    State(state): State<Arc<MockState>>,
    Path(model_action): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let (model, action) = model_action.split_once(':').unwrap_or((&model_action, ""));
    let mut recorded = body.clone();
    recorded["model"] = model.into();
    let call_no = state.record(&format!("/v1beta/models/{model_action}"), &headers, &recorded);
    if headers.get("x-goog-api-key").and_then(|v| v.to_str().ok()) != Some(state.api_key.as_str()) {
        return gemini_error(400, "API key not valid. Please pass a valid API key.");
    }
    let d = directives(model);
    if let Some((status, msg)) = failure_for(&d, call_no) {
        return gemini_error(status, msg);
    }
    if action == "batchEmbedContents" {
        let embeddings: Vec<Value> = body["requests"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|r| {
                let dims = r["outputDimensionality"].as_u64().unwrap_or(8) as usize;
                json!({"values": embed_text(&gemini_text(&r["content"]), dims)})
            })
            .collect();
        return Json(json!({"embeddings": embeddings})).into_response();
    }
    let contents = body["contents"].as_array().cloned().unwrap_or_default();
    let reply = format!("Echo: {}", last_text(&contents, "user", gemini_text));
    let prompt: u64 = contents.iter().map(|c| words(&gemini_text(c))).sum::<u64>().max(1);
    let tool_name = body["tools"][0]["functionDeclarations"][0]["name"].as_str().unwrap_or("get_weather").to_string();
    let usage = |completion: u64| json!({"promptTokenCount": prompt, "candidatesTokenCount": completion, "totalTokenCount": prompt + completion});
    delay(d.slow_ms).await;
    if !action.starts_with("streamGenerateContent") {
        let (parts, completion) = if d.tool {
            (json!([{"functionCall": {"name": tool_name, "args": {"location": "Paris"}}}]), 3)
        } else {
            (json!([{"text": reply}]), words(&reply))
        };
        let mut resp = json!({"responseId": format!("gem-{call_no}"), "modelVersion": model,
            "candidates": [{"index": 0, "finishReason": "STOP", "content": {"role": "model", "parts": parts}}]});
        if !d.no_usage {
            resp["usageMetadata"] = usage(completion);
        }
        return Json(resp).into_response();
    }
    let chunk = |v: Value| Bytes::from(format!("data: {v}\r\n\r\n"));
    let mut chunks = Vec::new();
    if d.tool {
        chunks.push(chunk(json!({"responseId": format!("gem-{call_no}"), "candidates": [{"content": {"role": "model", "parts": [{"functionCall": {"name": tool_name, "args": {"location": "Paris"}}}]}, "finishReason": "STOP"}], "usageMetadata": usage(3)})));
    } else {
        let ws = reply_words(&reply);
        let n = ws.len();
        for (i, w) in ws.into_iter().enumerate() {
            let mut c = json!({"responseId": format!("gem-{call_no}"), "modelVersion": model, "candidates": [{"content": {"role": "model", "parts": [{"text": w}]}}]});
            if d.mid_fail && i == 2 {
                chunks.push(chunk(
                    json!({"error": {"code": 503, "message": "The model is overloaded", "status": "UNAVAILABLE"}}),
                ));
                break;
            }
            if i + 1 == n {
                c["candidates"][0]["finishReason"] = "STOP".into();
                if !d.no_usage {
                    c["usageMetadata"] = usage(words(&reply));
                }
            }
            chunks.push(chunk(c));
        }
    }
    stream_body(chunks, d.drip_ms.unwrap_or(1), "text/event-stream")
}

// ---------------------------------------------------------------------------------------------
// Bedrock Converse: /model/{id}/converse[-stream]
// ---------------------------------------------------------------------------------------------

fn bedrock_error(status: u16, message: &str) -> Response {
    let kind = match status {
        400 => "ValidationException",
        403 => "AccessDeniedException",
        404 => "ResourceNotFoundException",
        429 => "ThrottlingException",
        503 => "ServiceUnavailableException",
        _ => "InternalServerException",
    };
    let message = if message.contains("context length") { "Input is too long for requested model." } else { message };
    let mut r = json_error(status, json!({"message": message}));
    r.headers_mut().insert("x-amzn-errortype", kind.parse().unwrap());
    r
}

fn bedrock_text(m: &Value) -> String {
    m["content"]
        .as_array()
        .map(|cs| cs.iter().filter_map(|c| c["text"].as_str()).collect::<Vec<_>>().join(" "))
        .unwrap_or_default()
}

fn es(event: &str, payload: Value) -> Bytes {
    Bytes::from(lv_event(
        &[(":event-type", event), (":content-type", "application/json"), (":message-type", "event")],
        payload.to_string().as_bytes(),
    ))
}

/// Event-stream framing (kept local so the mock has no dependency on LLMVega crates).
pub(crate) fn lv_event(headers: &[(&str, &str)], payload: &[u8]) -> Vec<u8> {
    let mut h = Vec::new();
    for (k, v) in headers {
        h.push(k.len() as u8);
        h.extend_from_slice(k.as_bytes());
        h.push(7);
        h.extend_from_slice(&(v.len() as u16).to_be_bytes());
        h.extend_from_slice(v.as_bytes());
    }
    let total = 12 + h.len() + payload.len() + 4;
    let mut m = Vec::with_capacity(total);
    m.extend_from_slice(&(total as u32).to_be_bytes());
    m.extend_from_slice(&(h.len() as u32).to_be_bytes());
    let pc = crc32fast::hash(&m);
    m.extend_from_slice(&pc.to_be_bytes());
    m.extend_from_slice(&h);
    m.extend_from_slice(payload);
    let c = crc32fast::hash(&m);
    m.extend_from_slice(&c.to_be_bytes());
    m
}

pub(crate) async fn bedrock(
    State(state): State<Arc<MockState>>,
    Path((model, action)): Path<(String, String)>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let mut recorded = body.clone();
    recorded["model"] = model.clone().into();
    let call_no = state.record(&format!("/model/{model}/{action}"), &headers, &recorded);
    let auth = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).unwrap_or_default();
    let signed = auth.starts_with("AWS4-HMAC-SHA256 Credential=") && headers.contains_key("x-amz-date");
    if !signed && auth != format!("Bearer {}", state.api_key) {
        return bedrock_error(403, "The security token included in the request is invalid.");
    }
    let d = directives(&model);
    if let Some((status, msg)) = failure_for(&d, call_no) {
        return bedrock_error(status, msg);
    }
    let messages = body["messages"].as_array().cloned().unwrap_or_default();
    let reply = format!("Echo: {}", last_text(&messages, "user", bedrock_text));
    let prompt: u64 = messages.iter().map(|m| words(&bedrock_text(m))).sum::<u64>().max(1);
    let forced = body["toolConfig"]["toolChoice"]["tool"]["name"].as_str().map(String::from);
    let tool_name = forced
        .clone()
        .or_else(|| body["toolConfig"]["tools"][0]["toolSpec"]["name"].as_str().map(String::from))
        .unwrap_or_else(|| "get_weather".into());
    let use_tool = d.tool || forced.is_some();
    let usage = |c: u64| json!({"inputTokens": prompt, "outputTokens": c, "totalTokens": prompt + c});
    delay(d.slow_ms).await;
    if action == "converse" {
        let (content, stop, completion) = if use_tool {
            (
                json!([{"toolUse": {"toolUseId": "tooluse_mock1", "name": tool_name, "input": {"location": "Paris"}}}]),
                "tool_use",
                3,
            )
        } else {
            (json!([{"text": reply}]), "end_turn", words(&reply))
        };
        let mut resp = json!({"output": {"message": {"role": "assistant", "content": content}}, "stopReason": stop, "metrics": {"latencyMs": 1}});
        if !d.no_usage {
            resp["usage"] = usage(completion);
        }
        return Json(resp).into_response();
    }
    let mut chunks = vec![es("messageStart", json!({"role": "assistant"}))];
    let (stop, completion) = if use_tool {
        chunks.push(es(
            "contentBlockStart",
            json!({"contentBlockIndex": 0, "start": {"toolUse": {"toolUseId": "tooluse_mock1", "name": tool_name}}}),
        ));
        chunks.push(es(
            "contentBlockDelta",
            json!({"contentBlockIndex": 0, "delta": {"toolUse": {"input": "{\"location\":"}}}),
        ));
        chunks.push(es(
            "contentBlockDelta",
            json!({"contentBlockIndex": 0, "delta": {"toolUse": {"input": "\"Paris\"}"}}}),
        ));
        chunks.push(es("contentBlockStop", json!({"contentBlockIndex": 0})));
        ("tool_use", 3)
    } else {
        for (i, w) in reply_words(&reply).into_iter().enumerate() {
            chunks.push(es("contentBlockDelta", json!({"contentBlockIndex": 0, "delta": {"text": w}})));
            if d.mid_fail && i == 1 {
                chunks.push(Bytes::from(lv_event(
                    &[
                        (":exception-type", "throttlingException"),
                        (":content-type", "application/json"),
                        (":message-type", "exception"),
                    ],
                    br#"{"message":"Too many requests, please wait before trying again."}"#,
                )));
                return stream_body(chunks, d.drip_ms.unwrap_or(1), "application/vnd.amazon.eventstream");
            }
        }
        chunks.push(es("contentBlockStop", json!({"contentBlockIndex": 0})));
        ("end_turn", words(&reply))
    };
    chunks.push(es("messageStop", json!({"stopReason": stop})));
    if !d.no_usage {
        chunks.push(es("metadata", json!({"usage": usage(completion), "metrics": {"latencyMs": 1}})));
    }
    stream_body(chunks, d.drip_ms.unwrap_or(1), "application/vnd.amazon.eventstream")
}

// ---------------------------------------------------------------------------------------------
// Cohere v2
// ---------------------------------------------------------------------------------------------

fn cohere_auth(state: &MockState, headers: &HeaderMap) -> Option<Response> {
    let ok =
        headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) == Some(&format!("Bearer {}", state.api_key));
    (!ok).then(|| json_error(401, json!({"id": "x", "message": "invalid api token"})))
}

pub(crate) async fn cohere_chat(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let call_no = state.record("/v2/chat", &headers, &body);
    if let Some(r) = cohere_auth(&state, &headers) {
        return r;
    }
    let model = body["model"].as_str().unwrap_or_default().to_string();
    let d = directives(&model);
    if let Some((status, msg)) = failure_for(&d, call_no) {
        let msg = if msg.contains("context length") {
            "too many tokens: total number of tokens in the prompt exceeds the context length"
        } else {
            msg
        };
        return json_error(status, json!({"id": "x", "message": msg}));
    }
    let messages = body["messages"].as_array().cloned().unwrap_or_default();
    let reply = format!("Echo: {}", last_text(&messages, "user", |m| content_text(&m["content"])));
    let prompt: u64 = messages.iter().map(|m| words(&content_text(&m["content"]))).sum::<u64>().max(1);
    let usage = |c: u64| json!({"billed_units": {"input_tokens": prompt, "output_tokens": c}, "tokens": {"input_tokens": prompt + 10, "output_tokens": c}});
    delay(d.slow_ms).await;
    if !body["stream"].as_bool().unwrap_or(false) {
        let mut resp = json!({"id": format!("co-{call_no}"), "finish_reason": "COMPLETE",
            "message": {"role": "assistant", "content": [{"type": "text", "text": reply}]}});
        if !d.no_usage {
            resp["usage"] = usage(words(&reply));
        }
        return Json(resp).into_response();
    }
    let ev = |v: Value| Bytes::from(format!("event: {}\ndata: {v}\n\n", v["type"].as_str().unwrap_or_default()));
    let mut chunks = vec![ev(
        json!({"type": "message-start", "id": format!("co-{call_no}"), "delta": {"message": {"role": "assistant"}}}),
    )];
    for w in reply_words(&reply) {
        chunks.push(ev(json!({"type": "content-delta", "index": 0, "delta": {"message": {"content": {"text": w}}}})));
    }
    let mut end = json!({"type": "message-end", "delta": {"finish_reason": "COMPLETE"}});
    if !d.no_usage {
        end["delta"]["usage"] = usage(words(&reply));
    }
    chunks.push(ev(end));
    stream_body(chunks, d.drip_ms.unwrap_or(1), "text/event-stream")
}

pub(crate) async fn cohere_rerank(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let call_no = state.record("/v2/rerank", &headers, &body);
    if let Some(r) = cohere_auth(&state, &headers) {
        return r;
    }
    if let Some((status, msg)) = failure_for(&directives(body["model"].as_str().unwrap_or_default()), call_no) {
        return json_error(status, json!({"message": msg}));
    }
    // Relevance = fraction of query words contained in the document.
    let query: Vec<String> =
        body["query"].as_str().unwrap_or_default().to_lowercase().split_whitespace().map(String::from).collect();
    let mut results: Vec<(usize, f64)> = body["documents"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .map(|(i, d)| {
            let doc = d.as_str().unwrap_or_default().to_lowercase();
            let hits = query.iter().filter(|q| doc.contains(q.as_str())).count();
            (i, hits as f64 / query.len().max(1) as f64)
        })
        .collect();
    results.sort_by(|a, b| b.1.total_cmp(&a.1));
    if let Some(n) = body["top_n"].as_u64() {
        results.truncate(n as usize);
    }
    let results: Vec<Value> = results.into_iter().map(|(i, s)| json!({"index": i, "relevance_score": s})).collect();
    Json(json!({"id": format!("rr-{call_no}"), "results": results, "meta": {"billed_units": {"search_units": 1}}}))
        .into_response()
}

pub(crate) async fn cohere_embed(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    state.record("/v2/embed", &headers, &body);
    if let Some(r) = cohere_auth(&state, &headers) {
        return r;
    }
    let texts: Vec<String> =
        body["texts"].as_array().into_iter().flatten().filter_map(|t| t.as_str().map(String::from)).collect();
    let dims = body["output_dimension"].as_u64().unwrap_or(8) as usize;
    let floats: Vec<Value> = texts.iter().map(|t| json!(embed_text(t, dims))).collect();
    let tokens: u64 = texts.iter().map(|t| words(t).max(1)).sum();
    Json(json!({"id": "e", "embeddings": {"float": floats}, "texts": texts, "meta": {"billed_units": {"input_tokens": tokens}}})).into_response()
}

// ---------------------------------------------------------------------------------------------
// Ollama native
// ---------------------------------------------------------------------------------------------

pub(crate) async fn ollama_chat(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let call_no = state.record("/api/chat", &headers, &body);
    let model = body["model"].as_str().unwrap_or_default().to_string();
    let d = directives(&model);
    if let Some((status, msg)) = failure_for(&d, call_no) {
        return json_error(status, json!({"error": msg}));
    }
    let messages = body["messages"].as_array().cloned().unwrap_or_default();
    let reply =
        format!("Echo: {}", last_text(&messages, "user", |m| m["content"].as_str().unwrap_or_default().to_string()));
    let prompt: u64 = messages.iter().map(|m| words(m["content"].as_str().unwrap_or_default())).sum::<u64>().max(1);
    let tool_name = body["tools"][0]["function"]["name"].as_str().unwrap_or("get_weather").to_string();
    delay(d.slow_ms).await;
    let done = |c: u64, reason: &str| {
        let mut v = json!({"model": model, "created_at": "2026-01-01T00:00:00Z", "message": {"role": "assistant", "content": ""}, "done": true, "done_reason": reason});
        if !d.no_usage {
            v["prompt_eval_count"] = prompt.into();
            v["eval_count"] = c.into();
        }
        v
    };
    // Ollama streams unless told otherwise.
    if body["stream"].as_bool() == Some(false) {
        let mut v = done(words(&reply), "stop");
        if d.tool {
            v["message"]["tool_calls"] = json!([{"function": {"name": tool_name, "arguments": {"location": "Paris"}}}]);
        } else {
            v["message"]["content"] = reply.clone().into();
        }
        return Json(v).into_response();
    }
    let line = |v: Value| Bytes::from(format!("{v}\n"));
    let mut chunks = Vec::new();
    if d.tool {
        chunks.push(line(json!({"model": model, "message": {"role": "assistant", "content": "", "tool_calls": [{"function": {"name": tool_name, "arguments": {"location": "Paris"}}}]}, "done": false})));
    } else {
        for w in reply_words(&reply) {
            chunks.push(line(json!({"model": model, "message": {"role": "assistant", "content": w}, "done": false})));
        }
    }
    chunks.push(line(done(words(&reply), "stop")));
    stream_body(chunks, d.drip_ms.unwrap_or(1), "application/x-ndjson")
}

pub(crate) async fn ollama_embed(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    state.record("/api/embed", &headers, &body);
    let inputs: Vec<String> = match &body["input"] {
        Value::String(s) => vec![s.clone()],
        Value::Array(a) => a.iter().filter_map(|v| v.as_str().map(String::from)).collect(),
        _ => vec![],
    };
    let dims = body["dimensions"].as_u64().unwrap_or(8) as usize;
    let embs: Vec<Value> = inputs.iter().map(|t| json!(embed_text(t, dims))).collect();
    Json(json!({"model": body["model"], "embeddings": embs, "prompt_eval_count": inputs.len()})).into_response()
}
