//! Serving client wire formats other than OpenAI chat (Responses, Anthropic Messages, Gemini).
//!
//! For each attempt the router picks a deployment; if that deployment serves the client's format
//! natively the raw request is forwarded unchanged (only the model is rewritten), otherwise the
//! request goes through the IR and the provider adapter and the result is encoded back into the
//! client's format. Either way the caller receives a byte stream in the client's format.

use bytes::Bytes;
use futures::{StreamExt, stream};
use lv_providers::{NativeApi, exec};
use lv_types::{
    Conversation, LvError,
    wire::{anthropic_messages, gemini_generate, openai_responses},
};
use serde_json::{Value, json};

use crate::{Engine, ForwardBody, ForwardOutcome, Forwarded, target_for};

/// The client-facing format of a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientFormat {
    /// OpenAI Responses API (`/v1/responses`).
    Responses,
    /// Anthropic Messages API (`/v1/messages`).
    AnthropicMessages,
    /// Anthropic token counting (`/v1/messages/count_tokens`).
    AnthropicCountTokens,
    /// Gemini `generateContent` / `streamGenerateContent`.
    Gemini,
    /// Gemini `countTokens`.
    GeminiCountTokens,
}

impl ClientFormat {
    /// The native API and path a deployment must serve to receive the request unchanged.
    fn native(self) -> Option<(NativeApi, &'static str)> {
        match self {
            ClientFormat::Responses => Some((NativeApi::OpenAi, "responses")),
            ClientFormat::AnthropicMessages => Some((NativeApi::Anthropic, "messages")),
            ClientFormat::AnthropicCountTokens => Some((NativeApi::Anthropic, "messages/count_tokens")),
            ClientFormat::Gemini | ClientFormat::GeminiCountTokens => None,
        }
    }

    fn content_type(self, streaming: bool) -> &'static str {
        if streaming { "text/event-stream" } else { "application/json" }
    }

    fn encode_output(self, out: &lv_types::ModelOutput) -> Value {
        match self {
            ClientFormat::Responses => openai_responses::encode_response(out),
            ClientFormat::AnthropicMessages => anthropic_messages::encode_response(out),
            _ => gemini_generate::encode_response(out),
        }
    }
}

fn once(content_type: &str, body: Value) -> Forwarded {
    let bytes = Bytes::from(serde_json::to_vec(&body).unwrap_or_default());
    Forwarded { content_type: Some(content_type.to_string()), body: Box::pin(stream::once(async { Ok(bytes) })) }
}

fn sse(name: &str, data: &Value) -> Bytes {
    Bytes::from(format!("event: {name}\ndata: {data}\n\n"))
}

/// Encodes a delta stream as SSE in the client's format.
fn encode_stream(format: ClientFormat, mut deltas: exec::DeltaStream) -> exec::ByteStream {
    Box::pin(async_stream::stream! {
        match format {
            ClientFormat::Responses => {
                let mut enc = openai_responses::EventEncoder::default();
                while let Some(item) = deltas.next().await {
                    match item {
                        Ok(d) => for (n, v) in enc.encode(&d) { yield Ok(sse(&n, &v)); },
                        Err(e) => { let (n, v) = enc.fail(&e); yield Ok(sse(&n, &v)); return; }
                    }
                }
                for (n, v) in enc.finish() { yield Ok(sse(&n, &v)); }
            }
            ClientFormat::AnthropicMessages => {
                let mut enc = anthropic_messages::EventEncoder::default();
                while let Some(item) = deltas.next().await {
                    match item {
                        Ok(d) => for (n, v) in enc.encode(&d) { yield Ok(sse(&n, &v)); },
                        Err(e) => { yield Ok(Bytes::from(anthropic_messages::encode_stream_error(&e))); return; }
                    }
                }
                for (n, v) in enc.finish() { yield Ok(sse(&n, &v)); }
            }
            _ => {
                let mut enc = gemini_generate::ChunkEncoder::default();
                while let Some(item) = deltas.next().await {
                    match item {
                        Ok(d) => if let Some(c) = enc.encode(&d) { yield Ok(Bytes::from(format!("data: {c}\r\n\r\n"))); },
                        Err(e) => { yield Ok(Bytes::from(format!("data: {}\r\n\r\n", gemini_generate::encode_error(&e)))); return; }
                    }
                }
                yield Ok(Bytes::from(format!("data: {}\r\n\r\n", enc.finish())));
            }
        }
    })
}

/// Rough token estimate for count-tokens requests served without a native endpoint.
fn estimate_tokens(conv: &Conversation) -> u64 {
    let mut text = conv.text_for_estimation();
    for t in &conv.tools {
        text.push_str(&t.name);
        text.push_str(&t.parameters.to_string());
    }
    exec::estimate_tokens(&text)
}

impl Engine {
    /// `/v1/responses/compact`: a deployment serving the Responses API natively compacts by itself,
    /// and any other is asked to write a summary. `raw` carries the items to compact.
    pub async fn compact(
        &self,
        model: &str,
        raw: &Value,
        summary: &Result<Conversation, LvError>,
        access: &lv_router::ModelAccess,
    ) -> Result<ForwardOutcome, LvError> {
        let ctx = lv_router::RequestCtx { access: access.clone(), ..Default::default() };
        let client = &self.client;
        let (response, meta) = self
            .router
            .execute(model, &ctx, |dep, attempt| async move {
                let client = dep.payload.client_or(client);
                let target = target_for(&dep, &attempt)?;
                let adapter = dep.payload.adapter.clone();
                if adapter.supports_native(NativeApi::OpenAi, "responses") {
                    let body = ForwardBody::Json(raw.clone());
                    return exec::forward(
                        client,
                        adapter.as_ref(),
                        &target,
                        NativeApi::OpenAi,
                        "responses/compact",
                        &body,
                        &[],
                    )
                    .await;
                }
                let conv = summary.as_ref().map_err(Clone::clone)?;
                let res = exec::chat(client, adapter.as_ref(), conv, &target).await?;
                Ok(once("application/json", openai_responses::encode_compaction(&res.output)))
            })
            .await?;
        Ok(ForwardOutcome { response, meta })
    }

    /// Serves `raw` (already in `format`) for `model`. `conv` is the request decoded into the IR;
    /// it is only needed when a deployment has no native support, so a decoding error is
    /// reported only in that case.
    pub async fn serve_format(
        &self,
        format: ClientFormat,
        model: &str,
        raw: &Value,
        conv: &Result<Conversation, LvError>,
        extra_headers: &[(String, String)],
        access: &lv_router::ModelAccess,
    ) -> Result<ForwardOutcome, LvError> {
        let ctx = lv_router::RequestCtx { access: access.clone(), ..Default::default() };
        let client = &self.client;
        let (response, meta) = self
            .router
            .execute(model, &ctx, |dep, attempt| async move {
                let client = dep.payload.client_or(client);
                let target = target_for(&dep, &attempt)?;
                let adapter = dep.payload.adapter.clone();
                if let Some((api, path)) = format.native()
                    && adapter.supports_native(api, path)
                {
                    return exec::forward(
                        client,
                        adapter.as_ref(),
                        &target,
                        api,
                        path,
                        &ForwardBody::Json(raw.clone()),
                        extra_headers,
                    )
                    .await;
                }
                let conv = conv.as_ref().map_err(Clone::clone)?;
                match format {
                    ClientFormat::AnthropicCountTokens => {
                        Ok(once("application/json", json!({"input_tokens": estimate_tokens(conv)})))
                    }
                    ClientFormat::GeminiCountTokens => {
                        Ok(once("application/json", json!({"totalTokens": estimate_tokens(conv)})))
                    }
                    _ if conv.stream => {
                        let s = exec::chat_stream(client, adapter, conv, &target).await?;
                        Ok(Forwarded {
                            content_type: Some(format.content_type(true).into()),
                            body: encode_stream(format, s.stream),
                        })
                    }
                    _ => {
                        let res = exec::chat(client, adapter.as_ref(), conv, &target).await?;
                        Ok(once(format.content_type(false), format.encode_output(&res.output)))
                    }
                }
            })
            .await?;
        Ok(ForwardOutcome { response, meta })
    }
}
