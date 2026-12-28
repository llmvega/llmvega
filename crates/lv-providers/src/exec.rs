//! Executes adapter-built requests: transport, timeouts, error classification, stream
//! normalisation and usage estimation. Shared by every provider.

use std::{borrow::Cow, pin::Pin, sync::Arc, time::Duration};

use futures::{Stream, StreamExt, stream};
use lv_http::{EventStreamDecoder, SseDecoder, SseEvent, parse_retry_after};
use lv_types::{
    Conversation, EmbeddingInput, EmbeddingOutput, EmbeddingRequest, ErrorKind, LvError, ModelOutput, OutputDelta,
    RerankOutput, RerankRequest, TransformReport, Usage,
};
use serde_json::Value;

use crate::{HttpRequest, NativeApi, ProviderAdapter, Secret, StreamFormat, Target};

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(600);
pub const DEFAULT_STREAM_TIMEOUT: Duration = Duration::from_secs(120);

pub type DeltaStream = Pin<Box<dyn Stream<Item = Result<OutputDelta, LvError>> + Send>>;

#[derive(Debug)]
pub struct ChatResult {
    pub output: ModelOutput,
    pub report: TransformReport,
}

pub struct ChatStream {
    /// Normalised deltas. Always ends with exactly one `Usage` delta unless it ends in an error.
    pub stream: DeltaStream,
    pub report: TransformReport,
}

/// Rough token estimate used only when a provider reports no usage (~4 characters per token).
pub fn estimate_tokens(text: &str) -> u64 {
    (text.chars().count() as u64).div_ceil(4)
}

fn estimated_usage(prompt_tokens: u64, completion_text: &str) -> Usage {
    Usage { estimated: true, ..Usage::new(prompt_tokens, estimate_tokens(completion_text)) }
}

async fn send(
    client: &reqwest::Client,
    req: &HttpRequest,
    timeout: Option<Duration>,
    target: &Target,
) -> Result<reqwest::Response, LvError> {
    let body = serde_json::to_vec(&req.body).map_err(|e| LvError::internal(format!("cannot encode request: {e}")))?;
    let mut rb = client.post(&req.url).body(body);
    if !req.headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("content-type")) {
        rb = rb.header("content-type", "application/json");
    }
    for (k, v) in &req.headers {
        rb = rb.header(k, v);
    }
    if let Some(t) = timeout {
        rb = rb.timeout(t);
    }
    rb.send().await.map_err(|e| transport_error(e, target))
}

pub(crate) fn transport_error(e: reqwest::Error, target: &Target) -> LvError {
    let kind = if e.is_timeout() { ErrorKind::Timeout } else { ErrorKind::ApiConnection };
    LvError::new(kind, format!("upstream request failed: {e}"))
        .with_provider(&target.provider)
        .with_model(&target.model)
}

fn timeout_error(target: &Target, what: &str, after: Duration) -> LvError {
    LvError::new(ErrorKind::Timeout, format!("{what} after {}ms", after.as_millis()))
        .with_provider(&target.provider)
        .with_model(&target.model)
}

/// Reads a non-2xx response body and lets the adapter classify it.
pub(crate) async fn upstream_error(adapter: &dyn ProviderAdapter, resp: reqwest::Response, target: &Target) -> LvError {
    let status = resp.status().as_u16();
    let retry_after = parse_retry_after(resp.headers().get("retry-after").and_then(|v| v.to_str().ok()));
    let body = resp.text().await.unwrap_or_default();
    adapter.classify_error(status, retry_after, &body).with_model(&target.model)
}

async fn read_json(resp: reqwest::Response, target: &Target) -> Result<Value, LvError> {
    let bytes = resp.bytes().await.map_err(|e| transport_error(e, target))?;
    serde_json::from_slice(&bytes).map_err(|e| {
        LvError::new(ErrorKind::ApiConnection, format!("upstream returned invalid JSON: {e}"))
            .with_provider(&target.provider)
            .with_model(&target.model)
    })
}

/// Reads the target's secret manager references, then merges in request-time credentials (OAuth
/// tokens, assumed roles), which may depend on what the references held.
pub(crate) async fn prepare<'a>(
    client: &reqwest::Client,
    adapter: &dyn ProviderAdapter,
    target: &'a Target,
) -> Result<Cow<'a, Target>, LvError> {
    let mut target = Cow::Borrowed(target);
    if let Some(lookup) = target.secrets.clone()
        && target.has_secret_references()
    {
        let failed = |e: LvError, t: &Target| e.with_provider(&t.provider).with_model(&t.model);
        let t = target.to_mut();
        let refers = |s: &str| s.contains("${secret:");
        if let Some(key) = t.api_key.as_ref().filter(|k| refers(k.expose())) {
            let value = lookup.expand(key.expose()).await;
            t.api_key = Some(Secret::new(value.map_err(|e| failed(e, t))?));
        }
        let mut credentials = std::mem::take(&mut t.credentials);
        for value in credentials.values_mut().filter(|v| refers(v.expose())) {
            *value = Secret::new(lookup.expand(value.expose()).await.map_err(|e| failed(e, t))?);
        }
        t.credentials = credentials;
        let mut headers = std::mem::take(&mut t.headers);
        for value in headers.values_mut().filter(|v| refers(v)) {
            *value = lookup.expand(value).await.map_err(|e| failed(e, t))?;
        }
        t.headers = headers;
    }
    let Some(source) = adapter.credential_source() else {
        return Ok(target);
    };
    let extra = source.resolve(client, &target).await.map_err(|e| e.with_model(&target.model))?;
    if extra.is_empty() {
        return Ok(target);
    }
    let t = target.to_mut();
    for (k, v) in extra {
        t.credentials.insert(k, Secret::new(v));
    }
    Ok(target)
}

pub async fn chat(
    client: &reqwest::Client,
    adapter: &dyn ProviderAdapter,
    conv: &Conversation,
    target: &Target,
) -> Result<ChatResult, LvError> {
    let target = &*prepare(client, adapter, target).await?;
    let mut report = TransformReport::default();
    let mut conv_ns;
    let conv = if conv.stream {
        conv_ns = conv.clone();
        conv_ns.stream = false;
        &conv_ns
    } else {
        conv
    };
    let req = adapter.build_chat(conv, target, &mut report)?;
    let resp = send(client, &req, Some(target.timeout.unwrap_or(DEFAULT_TIMEOUT)), target).await?;
    if !resp.status().is_success() {
        return Err(upstream_error(adapter, resp, target).await);
    }
    let mut body = read_json(resp, target).await?;
    // Asynchronous APIs (Replicate) return a pending job; poll until it settles.
    let deadline = std::time::Instant::now() + target.timeout.unwrap_or(DEFAULT_TIMEOUT);
    let mut delay = Duration::from_millis(100);
    while let Some(url) = adapter.poll_url(&body) {
        if std::time::Instant::now() >= deadline {
            return Err(timeout_error(target, "prediction still running", target.timeout.unwrap_or(DEFAULT_TIMEOUT)));
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(Duration::from_secs(2));
        let mut rb = client.get(&url).timeout(Duration::from_secs(30));
        for (k, v) in req.headers.iter().filter(|(k, _)| !k.eq_ignore_ascii_case("content-type")) {
            rb = rb.header(k, v);
        }
        let resp = rb.send().await.map_err(|e| transport_error(e, target))?;
        if !resp.status().is_success() {
            return Err(upstream_error(adapter, resp, target).await);
        }
        body = read_json(resp, target).await?;
    }
    let mut output = adapter.parse_chat(&body, target)?;
    if output.usage.is_none() {
        output.usage = Some(estimated_usage(estimate_tokens(&conv.text_for_estimation()), &output.text()));
    }
    Ok(ChatResult { output, report })
}

/// Opens a streaming call. Returns only after the first delta has arrived, so connection,
/// authentication and early upstream errors surface as `Err` (and can be retried) instead of
/// inside an already-started client stream.
pub async fn chat_stream(
    client: &reqwest::Client,
    adapter: Arc<dyn ProviderAdapter>,
    conv: &Conversation,
    target: &Target,
) -> Result<ChatStream, LvError> {
    let target = &*prepare(client, adapter.as_ref(), target).await?;
    let mut report = TransformReport::default();
    let mut conv = conv.clone();
    conv.stream = true;
    let req = adapter.build_chat(&conv, target, &mut report)?;
    let idle = target.stream_timeout.unwrap_or(DEFAULT_STREAM_TIMEOUT);

    let resp = tokio::time::timeout(idle, send(client, &req, None, target))
        .await
        .map_err(|_| timeout_error(target, "no response headers", idle))??;
    if !resp.status().is_success() {
        return Err(upstream_error(adapter.as_ref(), resp, target).await);
    }
    // Two-step streaming (Replicate): the first response names the URL that streams the output.
    let resp = if adapter.two_step_stream() {
        let created = read_json(resp, target).await?;
        let url = adapter.stream_url(&created).ok_or_else(|| {
            LvError::new(ErrorKind::ApiConnection, "upstream did not return a stream URL")
                .with_provider(&target.provider)
        })?;
        let mut rb = client.get(&url).header("accept", "text/event-stream");
        for (k, v) in req.headers.iter().filter(|(k, _)| !k.eq_ignore_ascii_case("content-type")) {
            rb = rb.header(k, v);
        }
        let streamed = tokio::time::timeout(idle, rb.send())
            .await
            .map_err(|_| timeout_error(target, "no stream response", idle))?
            .map_err(|e| transport_error(e, target))?;
        if !streamed.status().is_success() {
            return Err(upstream_error(adapter.as_ref(), streamed, target).await);
        }
        streamed
    } else {
        resp
    };

    let prompt_tokens = estimate_tokens(&conv.text_for_estimation());
    let target_owned = target.clone();
    let mut parser = adapter.stream_parser(target);
    let format = adapter.stream_format(target);
    let mut bytes = resp.bytes_stream();
    let deltas = async_stream::stream! {
        let target = target_owned;
        let mut decoder = Framer::new(format);
        let mut saw_usage = false;
        let mut completion_text = String::new();
        let mut finished = false;
        while !finished {
            let chunk = match tokio::time::timeout(idle, bytes.next()).await {
                Err(_) => {
                    yield Err(timeout_error(&target, "stream idle", idle));
                    return;
                }
                Ok(None) => break,
                Ok(Some(Err(e))) => {
                    yield Err(transport_error(e, &target));
                    return;
                }
                Ok(Some(Ok(chunk))) => chunk,
            };
            let events = match decoder.push(&chunk) {
                Ok(events) => events,
                Err(e) => {
                    yield Err(LvError::new(ErrorKind::ApiConnection, format!("corrupt upstream stream: {e}"))
                        .with_provider(&target.provider)
                        .with_model(&target.model));
                    return;
                }
            };
            for event in events {
                match parser.parse(&event) {
                    Ok(Some(ds)) => {
                        for d in ds {
                            match &d {
                                OutputDelta::Usage { .. } => saw_usage = true,
                                OutputDelta::Text { text, .. } | OutputDelta::Thinking { text, .. } => completion_text.push_str(text),
                                OutputDelta::ToolCallArguments { fragment, .. } => completion_text.push_str(fragment),
                                _ => {}
                            }
                            yield Ok(d);
                        }
                    }
                    Ok(None) => {
                        finished = true;
                        break;
                    }
                    Err(e) => {
                        drain_in_background(bytes);
                        yield Err(e.with_model(&target.model));
                        return;
                    }
                }
            }
        }
        if !finished
            && let Some(event) = decoder.finish()
                && let Ok(Some(ds)) = parser.parse(&event) {
                    for d in ds {
                        if matches!(d, OutputDelta::Usage { .. }) {
                            saw_usage = true;
                        }
                        yield Ok(d);
                    }
                }
        if finished {
            drain_in_background(bytes);
        }
        if !saw_usage {
            yield Ok(OutputDelta::Usage { usage: estimated_usage(prompt_tokens, &completion_text) });
        }
    };

    let mut deltas: DeltaStream = Box::pin(deltas);
    match deltas.next().await {
        Some(Ok(first)) => Ok(ChatStream { stream: Box::pin(stream::once(async { Ok(first) }).chain(deltas)), report }),
        Some(Err(e)) => Err(e),
        None => Err(LvError::new(ErrorKind::ApiConnection, "upstream closed the stream without data")
            .with_provider(&target.provider)),
    }
}

/// How long what is left of an upstream stream is read for once it has said it is done.
const DRAIN_WAIT: Duration = Duration::from_secs(2);

/// Reads what is left of an upstream stream that has said it is done (normally only the end of its
/// chunked body), apart from the caller, so that the connection goes back to the pool instead of
/// being closed. Dropping a body before its end closes the connection, and a new connection for every
/// streamed call costs a TLS handshake each time and, under load, runs out of local ports.
fn drain_in_background<S>(mut rest: S)
where
    S: Stream<Item = reqwest::Result<bytes::Bytes>> + Send + Unpin + 'static,
{
    tokio::spawn(async move {
        let _ = tokio::time::timeout(DRAIN_WAIT, async { while let Some(Ok(_)) = rest.next().await {} }).await;
    });
}

pub async fn embed(
    client: &reqwest::Client,
    adapter: &dyn ProviderAdapter,
    req: &EmbeddingRequest,
    target: &Target,
) -> Result<EmbeddingOutput, LvError> {
    let target = &*prepare(client, adapter, target).await?;
    let limit = adapter.embedding_batch_limit(target).filter(|n| *n > 0 && req.inputs.len() > *n);
    let Some(limit) = limit else {
        return embed_once(client, adapter, req, target).await;
    };
    // At most this many of a split request's calls are in flight at once.
    const IN_FLIGHT: usize = 8;
    let parts: Vec<EmbeddingRequest> =
        req.inputs.chunks(limit).map(|chunk| EmbeddingRequest { inputs: chunk.to_vec(), ..req.clone() }).collect();
    // Boxed and gathered first, so no closure is held across the await (which keeps the future
    // `Send` for any lifetime, as a server's handlers need).
    type Call<'a> = Pin<Box<dyn std::future::Future<Output = Result<EmbeddingOutput, LvError>> + Send + 'a>>;
    let calls: Vec<Call<'_>> =
        parts.iter().map(|part| Box::pin(embed_once(client, adapter, part, target)) as Call<'_>).collect();
    let outs: Vec<EmbeddingOutput> =
        stream::iter(calls).buffered(IN_FLIGHT).collect::<Vec<_>>().await.into_iter().collect::<Result<_, _>>()?;
    let mut joined =
        EmbeddingOutput { model: outs.first().map(|o| o.model.clone()).unwrap_or_default(), ..Default::default() };
    for out in outs {
        joined.usage.prompt_tokens += out.usage.prompt_tokens;
        joined.usage.total_tokens += out.usage.total_tokens;
        joined.usage.estimated |= out.usage.estimated;
        joined.data.extend(out.data);
    }
    Ok(joined)
}

/// One embedding call. Usage the provider does not report is estimated from the input.
async fn embed_once(
    client: &reqwest::Client,
    adapter: &dyn ProviderAdapter,
    req: &EmbeddingRequest,
    target: &Target,
) -> Result<EmbeddingOutput, LvError> {
    let http = adapter.build_embedding(req, target)?;
    let resp = send(client, &http, Some(target.timeout.unwrap_or(DEFAULT_TIMEOUT)), target).await?;
    if !resp.status().is_success() {
        return Err(upstream_error(adapter, resp, target).await);
    }
    let body = read_json(resp, target).await?;
    let mut out = adapter.parse_embedding(&body, target)?;
    if out.usage.prompt_tokens == 0 {
        let text: String = req
            .inputs
            .iter()
            .map(|i| match i {
                EmbeddingInput::Text(t) => t.clone(),
                EmbeddingInput::Tokens(t) => "    ".repeat(t.len()),
            })
            .collect();
        let tokens = estimate_tokens(&text);
        out.usage = Usage { estimated: true, ..Usage::new(tokens, 0) };
    }
    Ok(out)
}

/// Splits a byte stream into events according to the provider's stream framing.
enum Framer {
    Sse(SseDecoder),
    Aws(EventStreamDecoder),
    Lines(Vec<u8>),
}

impl Framer {
    fn new(format: StreamFormat) -> Self {
        match format {
            StreamFormat::Sse => Framer::Sse(SseDecoder::new()),
            StreamFormat::AwsEventStream => Framer::Aws(EventStreamDecoder::new()),
            StreamFormat::NdJson => Framer::Lines(Vec::new()),
        }
    }

    fn push(&mut self, chunk: &[u8]) -> Result<Vec<SseEvent>, String> {
        match self {
            Framer::Sse(d) => Ok(d.push(chunk)),
            Framer::Aws(d) => Ok(d
                .push(chunk)?
                .into_iter()
                .map(|m| {
                    let event = match m.header(":message-type") {
                        Some("exception") | Some("error") => format!(
                            "exception:{}",
                            m.header(":exception-type").or_else(|| m.header(":error-code")).unwrap_or("unknown")
                        ),
                        _ => m.header(":event-type").unwrap_or_default().to_string(),
                    };
                    SseEvent { event: Some(event), data: String::from_utf8_lossy(&m.payload).into_owned(), id: None }
                })
                .collect()),
            Framer::Lines(buf) => {
                buf.extend_from_slice(chunk);
                let mut out = Vec::new();
                while let Some(pos) = buf.iter().position(|b| *b == b'\n') {
                    let line: Vec<u8> = buf.drain(..=pos).collect();
                    let line = String::from_utf8_lossy(&line).trim().to_string();
                    if !line.is_empty() {
                        out.push(SseEvent { data: line, ..Default::default() });
                    }
                }
                Ok(out)
            }
        }
    }

    fn finish(&mut self) -> Option<SseEvent> {
        match self {
            Framer::Sse(d) => d.finish(),
            Framer::Aws(_) => None,
            Framer::Lines(buf) => {
                let line = String::from_utf8_lossy(&std::mem::take(buf)).trim().to_string();
                (!line.is_empty()).then(|| SseEvent { data: line, ..Default::default() })
            }
        }
    }
}

pub async fn rerank(
    client: &reqwest::Client,
    adapter: &dyn ProviderAdapter,
    req: &RerankRequest,
    target: &Target,
) -> Result<RerankOutput, LvError> {
    let target = &*prepare(client, adapter, target).await?;
    let http = adapter.build_rerank(req, target)?;
    let resp = send(client, &http, Some(target.timeout.unwrap_or(DEFAULT_TIMEOUT)), target).await?;
    if !resp.status().is_success() {
        return Err(upstream_error(adapter, resp, target).await);
    }
    let body = read_json(resp, target).await?;
    adapter.parse_rerank(&body, req)
}

/// One field of a multipart form forwarded upstream.
#[derive(Debug, Clone)]
pub enum FormValue {
    Text(String),
    File { filename: String, content_type: Option<String>, data: bytes::Bytes },
}

#[derive(Debug, Clone)]
pub enum ForwardBody {
    Json(Value),
    Multipart(Vec<(String, FormValue)>),
}

pub type ByteStream = Pin<Box<dyn Stream<Item = Result<bytes::Bytes, LvError>> + Send>>;

/// A body sent as it is, for the native APIs that are not model calls (files, batches).
#[derive(Debug, Clone)]
pub enum NativeBody {
    None,
    Json(Value),
    Multipart(Vec<(String, FormValue)>),
}

/// Calls a provider's native OpenAI-style API with `method` at `path`, sending `body` unchanged:
/// no model is added. Answers the body and its content type; a failure is classified as the
/// provider's other errors are.
pub async fn native_call(
    client: &reqwest::Client,
    adapter: &dyn ProviderAdapter,
    target: &Target,
    method: reqwest::Method,
    path: &str,
    body: &NativeBody,
) -> Result<(bytes::Bytes, Option<String>), LvError> {
    let target = &*prepare(client, adapter, target).await?;
    let (url, headers) = adapter.openai_endpoint(target, path)?;
    let mut rb = client.request(method, &url);
    for (k, v) in headers.iter().filter(|(k, _)| !k.eq_ignore_ascii_case("content-type")) {
        rb = rb.header(k, v);
    }
    rb = match body {
        NativeBody::None => rb,
        NativeBody::Json(v) => {
            rb.header("content-type", "application/json").body(serde_json::to_vec(v).unwrap_or_default())
        }
        NativeBody::Multipart(fields) => {
            let mut form = reqwest::multipart::Form::new();
            for (name, value) in fields {
                form = match value {
                    FormValue::Text(t) => form.text(name.clone(), t.clone()),
                    FormValue::File { filename, content_type, data } => {
                        let mut part = reqwest::multipart::Part::bytes(data.to_vec()).file_name(filename.clone());
                        if let Some(ct) = content_type {
                            part = part
                                .mime_str(ct)
                                .map_err(|e| LvError::bad_request(format!("invalid content type: {e}")))?;
                        }
                        form.part(name.clone(), part)
                    }
                };
            }
            rb.multipart(form)
        }
    };
    let timeout = target.timeout.unwrap_or(DEFAULT_TIMEOUT);
    let resp = tokio::time::timeout(timeout, rb.timeout(timeout).send())
        .await
        .map_err(|_| timeout_error(target, "no response", timeout))?
        .map_err(|e| transport_error(e, target))?;
    if !resp.status().is_success() {
        return Err(upstream_error(adapter, resp, target).await);
    }
    let content_type = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).map(String::from);
    let bytes = resp.bytes().await.map_err(|e| transport_error(e, target))?;
    Ok((bytes, content_type))
}

/// Sends a request to a provider's own API as the caller sent it: the method, path, body and
/// headers unchanged, with the provider's credentials put in place of any the caller sent. The
/// response comes back whatever its status, for the caller to read as it streams; only a failure
/// to reach the provider, or to start answering within `timeout`, is an error. `client` should not
/// follow redirects, which could take the credentials elsewhere.
#[allow(clippy::too_many_arguments)]
pub async fn pass_through(
    client: &reqwest::Client,
    adapter: &dyn ProviderAdapter,
    target: &Target,
    method: reqwest::Method,
    path: &str,
    headers: &[(String, String)],
    body: bytes::Bytes,
    timeout: Option<Duration>,
) -> Result<reqwest::Response, LvError> {
    let target = &*prepare(client, adapter, target).await?;
    let (url, added) =
        adapter.pass_through(target, method.as_str(), path, &body).map_err(|e| e.with_model(&target.model))?;
    let timeout = timeout.or(target.timeout).unwrap_or(DEFAULT_TIMEOUT);
    send_as_sent(client, method, &url, headers, &added, body, timeout).await.map_err(|e| match e {
        SendFailure::Timeout => timeout_error(target, "no response", timeout),
        SendFailure::Transport(e) => transport_error(e, target),
    })
}

/// The address and headers for a WebSocket connection to a deployment's Realtime API, with its
/// credentials resolved (an Azure Entra token, say).
pub async fn realtime_endpoint(
    client: &reqwest::Client,
    adapter: &dyn ProviderAdapter,
    target: &Target,
    query: &str,
) -> Result<(String, Vec<(String, String)>), LvError> {
    let target = &*prepare(client, adapter, target).await?;
    adapter.realtime_endpoint(target, query).map_err(|e| e.with_model(&target.model))
}

/// Why a request passed through got no response.
pub enum SendFailure {
    Timeout,
    Transport(reqwest::Error),
}

/// Sends `headers` with `added` in place of any of the same name, and `body`, to `url`, waiting
/// `timeout` for the response to start.
pub async fn send_as_sent(
    client: &reqwest::Client,
    method: reqwest::Method,
    url: &str,
    headers: &[(String, String)],
    added: &[(String, String)],
    body: bytes::Bytes,
    timeout: Duration,
) -> Result<reqwest::Response, SendFailure> {
    let mut rb = client.request(method, url);
    for (k, v) in headers.iter().filter(|(k, _)| !added.iter().any(|(a, _)| a.eq_ignore_ascii_case(k))) {
        rb = rb.header(k, v);
    }
    for (k, v) in added {
        rb = rb.header(k, v);
    }
    match tokio::time::timeout(timeout, rb.body(body).send()).await {
        Err(_) => Err(SendFailure::Timeout),
        Ok(Err(e)) if e.is_timeout() => Err(SendFailure::Timeout),
        Ok(Err(e)) => Err(SendFailure::Transport(e)),
        Ok(Ok(resp)) => Ok(resp),
    }
}

/// An upstream response streamed through unchanged.
pub struct Forwarded {
    pub content_type: Option<String>,
    pub body: ByteStream,
}

/// Forwards an OpenAI-format request with the model rewritten to the deployment's. Errors are
/// classified before any body bytes are returned, so the router can still retry.
pub async fn forward(
    client: &reqwest::Client,
    adapter: &dyn ProviderAdapter,
    target: &Target,
    api: NativeApi,
    path: &str,
    body: &ForwardBody,
    extra_headers: &[(String, String)],
) -> Result<Forwarded, LvError> {
    let target = &*prepare(client, adapter, target).await?;
    if api == NativeApi::OpenAi
        && let Some(flow) = adapter.media(path, body, target)
    {
        let flow = flow.map_err(|e| e.with_model(&target.model))?;
        return run_media(client, adapter, target, flow).await;
    }
    let (url, headers) = match api {
        NativeApi::OpenAi => adapter.openai_endpoint(target, path)?,
        NativeApi::Anthropic => adapter.anthropic_endpoint(target, path)?,
    };
    let mut rb = client.post(&url);
    for (k, v) in headers.iter().chain(extra_headers).filter(|(k, _)| !k.eq_ignore_ascii_case("content-type")) {
        rb = rb.header(k, v);
    }
    rb = match body {
        ForwardBody::Json(v) => {
            let mut v = v.clone();
            v["model"] = target.model.clone().into();
            rb.header("content-type", "application/json").body(serde_json::to_vec(&v).unwrap_or_default())
        }
        ForwardBody::Multipart(fields) => {
            let mut form = reqwest::multipart::Form::new().text("model", target.model.clone());
            for (name, value) in fields.iter().filter(|(n, _)| n != "model") {
                form = match value {
                    FormValue::Text(t) => form.text(name.clone(), t.clone()),
                    FormValue::File { filename, content_type, data } => {
                        let mut part = reqwest::multipart::Part::bytes(data.to_vec()).file_name(filename.clone());
                        if let Some(ct) = content_type {
                            part = part
                                .mime_str(ct)
                                .map_err(|e| LvError::bad_request(format!("invalid content type: {e}")))?;
                        }
                        form.part(name.clone(), part)
                    }
                };
            }
            rb.multipart(form)
        }
    };
    let streaming = matches!(body, ForwardBody::Json(v) if v.get("stream").and_then(Value::as_bool) == Some(true));
    if !streaming {
        rb = rb.timeout(target.timeout.unwrap_or(DEFAULT_TIMEOUT));
    }
    let idle = target.stream_timeout.unwrap_or(DEFAULT_STREAM_TIMEOUT);
    let resp =
        tokio::time::timeout(if streaming { idle } else { target.timeout.unwrap_or(DEFAULT_TIMEOUT) }, rb.send())
            .await
            .map_err(|_| timeout_error(target, "no response headers", idle))?
            .map_err(|e| transport_error(e, target))?;
    if !resp.status().is_success() {
        return Err(upstream_error(adapter, resp, target).await);
    }
    let content_type = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).map(String::from);
    let t = target.clone();
    let mut bytes = resp.bytes_stream();
    let body = async_stream::stream! {
        loop {
            match tokio::time::timeout(idle, bytes.next()).await {
                Err(_) => {
                    yield Err(timeout_error(&t, "stream idle", idle));
                    return;
                }
                Ok(None) => return,
                Ok(Some(Err(e))) => {
                    yield Err(transport_error(e, &t));
                    return;
                }
                Ok(Some(Ok(chunk))) => yield Ok(chunk),
            }
        }
    };
    Ok(Forwarded { content_type, body: Box::pin(body) })
}

/// Runs an image or audio request's calls in turn, within the deployment's timeout, pausing
/// between polls of a job still running. A failed call is classified as the provider's errors are,
/// so the router can still retry or fall back; the answer is given whole.
async fn run_media(
    client: &reqwest::Client,
    adapter: &dyn ProviderAdapter,
    target: &Target,
    flow: crate::media::MediaFlow,
) -> Result<Forwarded, LvError> {
    use crate::media::{MediaBody, Next, Reply};
    let timeout = target.timeout.unwrap_or(DEFAULT_TIMEOUT);
    let deadline = std::time::Instant::now() + timeout;
    let (mut step, mut then) = (flow.first, flow.then);
    let mut pause: Option<Duration> = None;
    let mut delay = Duration::from_millis(100);
    loop {
        if let Some(p) = pause {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left < p {
                return Err(timeout_error(target, "job still running", timeout));
            }
            tokio::time::sleep(p).await;
        }
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return Err(timeout_error(target, "no answer", timeout));
        }
        let mut rb = client.request(step.method.clone(), &step.url).timeout(left);
        for (k, v) in &step.headers {
            rb = rb.header(k, v);
        }
        rb = match step.body {
            MediaBody::None => rb,
            MediaBody::Json(v) => {
                rb.header("content-type", "application/json").body(serde_json::to_vec(&v).unwrap_or_default())
            }
            MediaBody::Raw { content_type, data } => rb.header("content-type", content_type).body(data),
            MediaBody::Multipart(fields) => rb.multipart(multipart_form(&fields)?),
        };
        let resp = rb.send().await.map_err(|e| transport_error(e, target))?;
        if !resp.status().is_success() {
            return Err(upstream_error(adapter, resp, target).await);
        }
        let content_type = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).map(String::from);
        let body = resp.bytes().await.map_err(|e| transport_error(e, target))?;
        match then(Reply { body, content_type }).map_err(|e| e.with_model(&target.model))? {
            Next::Send(s, t) => {
                (step, then, pause) = (s, t, None);
                delay = Duration::from_millis(100);
            }
            Next::Poll(s, t) => {
                (step, then, pause) = (s, t, Some(delay));
                delay = (delay * 2).min(Duration::from_secs(2));
            }
            Next::Done(answer) => {
                let body: ByteStream = Box::pin(stream::once(async move { Ok(answer.body) }));
                return Ok(Forwarded { content_type: Some(answer.content_type), body });
            }
        }
    }
}

fn multipart_form(fields: &[(String, FormValue)]) -> Result<reqwest::multipart::Form, LvError> {
    let mut form = reqwest::multipart::Form::new();
    for (name, value) in fields {
        form = match value {
            FormValue::Text(t) => form.text(name.clone(), t.clone()),
            FormValue::File { filename, content_type, data } => {
                let mut part = reqwest::multipart::Part::bytes(data.to_vec()).file_name(filename.clone());
                if let Some(ct) = content_type {
                    part = part.mime_str(ct).map_err(|e| LvError::bad_request(format!("invalid content type: {e}")))?;
                }
                form.part(name.clone(), part)
            }
        };
    }
    Ok(form)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ndjson_framing_handles_split_lines() {
        let mut f = Framer::new(StreamFormat::NdJson);
        assert!(f.push(b"{\"a\":1}\n{\"b\"").unwrap().len() == 1);
        let rest = f.push(b":2}\n\n").unwrap();
        assert_eq!(rest[0].data, "{\"b\":2}");
        f.push(b"{\"tail\":3}").unwrap();
        assert_eq!(f.finish().unwrap().data, "{\"tail\":3}");
    }

    #[test]
    fn aws_framing_maps_events_and_exceptions() {
        let mut f = Framer::new(StreamFormat::AwsEventStream);
        let mut bytes =
            lv_http::event_stream::encode_message(&[(":message-type", "event"), (":event-type", "messageStop")], b"{}");
        bytes.extend(lv_http::event_stream::encode_message(
            &[(":message-type", "exception"), (":exception-type", "throttlingException")],
            b"{\"message\":\"slow\"}",
        ));
        let evs = f.push(&bytes).unwrap();
        assert_eq!(evs[0].event.as_deref(), Some("messageStop"));
        assert_eq!(evs[1].event.as_deref(), Some("exception:throttlingException"));
    }

    #[test]
    fn token_estimate_rounds_up() {
        assert_eq!(estimate_tokens(""), 0);
        assert_eq!(estimate_tokens("abc"), 1);
        assert_eq!(estimate_tokens("abcdefgh"), 2);
        assert_eq!(estimate_tokens("héllo"), 2);
    }
}
