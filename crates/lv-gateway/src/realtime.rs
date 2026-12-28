//! The Realtime API (`GET /v1/realtime?model=...`): a WebSocket relayed to an OpenAI or Azure OpenAI
//! deployment of the model.
//!
//! The caller's key is checked when the connection opens, like any request (budgets, rate limits,
//! model access), and again with each `response.create`. Each response the provider finishes,
//! whether the client asked for it or the provider began it on hearing speech, settles its tokens
//! against the key's rate limits, and the key, its budgets and rate limits are checked again for
//! the next one: a key blocked, a budget spent or a rate limit reached mid-session ends the session. Routing picks the deployment as for any call, and a deployment that
//! refuses the connection in a way that may pass is followed by the next. Messages go both ways
//! unchanged. Each `response.done` the provider sends is recorded as a `realtime` request, with its
//! usage (text, audio, images, cached) costed at the model's own rates and counted against budgets.
//!
//! Browsers cannot set headers on a WebSocket, so the key may also come as the subprotocol
//! `openai-insecure-api-key.<key>`, as OpenAI's own browser clients send it. Guardrails cannot hear
//! audio, so a session is refused where guardrails apply. A session lasts at most an hour.

use std::{
    sync::{Arc, OnceLock},
    time::Duration,
};

use axum::{
    Extension,
    extract::{
        State, WebSocketUpgrade,
        ws::{CloseFrame, Message, WebSocket},
    },
    http::{HeaderMap, Uri},
    response::Response,
};
use chrono::{DateTime, Utc};
use futures::{SinkExt, StreamExt};
use lv_core::{CostBreakdown, CostContext, ExecMeta};
use lv_store::UsageEvent;
use lv_types::{ErrorKind, LvError, Usage};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{self, client::IntoClientRequest},
};
use uuid::Uuid;

use crate::{AppState, AuthContext, auth, handlers};

const MAX_SESSION: Duration = Duration::from_secs(3600);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const KEY_PROTOCOL: &str = "openai-insecure-api-key.";

/// A connection to the provider, over TLS or not.
trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}
type Upstream = WebSocketStream<Box<dyn Io>>;

/// The caller's key, wherever it came: a header, the query, or a WebSocket subprotocol.
pub(crate) fn key_in_protocols(headers: &HeaderMap) -> Option<&str> {
    headers
        .get("sec-websocket-protocol")?
        .to_str()
        .ok()?
        .split(',')
        .find_map(|p| p.trim().strip_prefix(KEY_PROTOCOL))
        .filter(|k| !k.is_empty())
}

fn query_pairs(query: Option<&str>) -> Vec<(&str, &str)> {
    query
        .unwrap_or_default()
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| p.split_once('=').unwrap_or((p, "")))
        .collect()
}

fn percent_decoded(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        if bytes[i] == b'%'
            && let (Some(h), Some(l)) =
                (bytes.get(i + 1).copied().and_then(hex), bytes.get(i + 2).copied().and_then(hex))
        {
            out.push((h * 16 + l) as u8);
            i += 3;
        } else {
            out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(crate) async fn upgrade(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<Arc<AuthContext>>,
    uri: Uri,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let call_id = handlers::new_call_id();
    let started_at = Utc::now();
    let opened = open(&state, &auth, &uri, &headers).await;
    let (upstream, meta, model) = match opened {
        Ok(opened) => opened,
        Err(e) => return handlers::error_response(&state, &call_id, e),
    };
    let presented = auth::presented_key(&headers, &state.key_headers)
        .map(String::from)
        .or_else(|| auth::query_key(uri.query()))
        .or_else(|| key_in_protocols(&headers).map(String::from));
    let client_ip = auth::request_ip(&state, None, &headers).map(|ip| ip.to_string());
    let session = Session { state, auth, meta, model, presented, client_ip, started_at };
    ws.protocols(["realtime"]).on_upgrade(move |socket| async move {
        if tokio::time::timeout(MAX_SESSION, session.relay(socket, upstream)).await.is_err() {
            tracing::debug!("closing a Realtime session at its time limit");
        }
    })
}

/// Checks the caller, picks a deployment and connects to it.
async fn open(
    state: &Arc<AppState>,
    auth: &AuthContext,
    uri: &Uri,
    headers: &HeaderMap,
) -> Result<(Upstream, ExecMeta, String), LvError> {
    let pairs = query_pairs(uri.query());
    let model = pairs
        .iter()
        .find(|(k, _)| *k == "model")
        .map(|(_, v)| percent_decoded(v))
        .filter(|m| !m.is_empty())
        .ok_or_else(|| LvError::bad_request("`model` is required: /v1/realtime?model=<model>").with_param("model"))?;
    if crate::guardrails::apply_to(state, auth, &model) {
        return Err(LvError::bad_request(
            "guardrails apply to this key or model, and they cannot hear a Realtime session, so it is not allowed here",
        ));
    }
    crate::metering::counts_as_call(auth);
    let access = auth::admit(state, auth, &model, None).await?;
    // The caller's own settings go on (`intent`, ...), but not the model, which is the deployment's,
    // nor the gateway's key.
    let query: Vec<String> =
        pairs.iter().filter(|(k, _)| *k != "model" && *k != "key").map(|(k, v)| format!("{k}={v}")).collect();
    let query = query.join("&");
    // Which version of the API the client speaks, as a header or, from a browser, a subprotocol.
    let beta = headers.get("openai-beta").and_then(|v| v.to_str().ok()).map(String::from).or_else(|| {
        let protocols = headers.get("sec-websocket-protocol")?.to_str().ok()?;
        protocols.split(',').any(|p| p.trim() == "openai-beta.realtime-v1").then(|| "realtime=v1".to_string())
    });
    let (upstream, meta) = state
        .engine
        .realtime(&model, &access, &query, |url, mut sent| {
            let beta = beta.clone();
            async move {
                if let Some(beta) = beta {
                    sent.push(("openai-beta".into(), beta));
                }
                connect(&url, &sent).await
            }
        })
        .await?;
    Ok((upstream, meta, model))
}

fn tls_config() -> Arc<rustls::ClientConfig> {
    static CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
            let config =
                rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                    .with_safe_default_protocol_versions()
                    .expect("the ring provider supports the default TLS versions")
                    .with_root_certificates(roots)
                    .with_no_client_auth();
            Arc::new(config)
        })
        .clone()
}

/// What a refused connection means, as a call's error would: so that routing can try the next
/// deployment where that may help.
fn refused(status: u16, body: &str) -> LvError {
    let kind = match status {
        400 => ErrorKind::BadRequest,
        401 => ErrorKind::Authentication,
        403 => ErrorKind::PermissionDenied,
        404 => ErrorKind::NotFound,
        408 => ErrorKind::Timeout,
        429 => ErrorKind::RateLimit,
        500..=599 => ErrorKind::ServiceUnavailable,
        _ => ErrorKind::ApiConnection,
    };
    let detail = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v.pointer("/error/message").and_then(Value::as_str).map(String::from))
        .unwrap_or_else(|| format!("status {status}"));
    LvError::new(kind, format!("the provider refused the Realtime connection: {detail}"))
}

async fn connect(url: &str, headers: &[(String, String)]) -> Result<Upstream, LvError> {
    let mut request =
        url.into_client_request().map_err(|e| LvError::bad_request(format!("not a WebSocket address: {e}")))?;
    for (k, v) in headers {
        let name = tungstenite::http::HeaderName::from_bytes(k.as_bytes())
            .map_err(|e| LvError::internal(format!("header `{k}`: {e}")))?;
        let value = tungstenite::http::HeaderValue::from_str(v)
            .map_err(|_| LvError::internal(format!("header `{k}` has a value that cannot be sent")))?;
        request.headers_mut().insert(name, value);
    }
    let secure = request.uri().scheme_str() == Some("wss");
    let host = request.uri().host().unwrap_or_default().trim_matches(['[', ']']).to_string();
    let port = request.uri().port_u16().unwrap_or(if secure { 443 } else { 80 });
    let unreachable = |e: std::io::Error| LvError::new(ErrorKind::ApiConnection, format!("cannot reach {host}: {e}"));
    let handshake = async {
        let tcp = tokio::net::TcpStream::connect((host.as_str(), port)).await.map_err(unreachable)?;
        tcp.set_nodelay(true).ok();
        let io: Box<dyn Io> = if secure {
            let name = rustls::pki_types::ServerName::try_from(host.clone())
                .map_err(|_| LvError::bad_request(format!("`{host}` is not a host name")))?;
            let tls = tokio_rustls::TlsConnector::from(tls_config()).connect(name, tcp).await.map_err(unreachable)?;
            Box::new(tls)
        } else {
            Box::new(tcp)
        };
        tokio_tungstenite::client_async(request, io).await.map_err(|e| match e {
            tungstenite::Error::Http(response) => {
                let body = response.body().as_deref().map(String::from_utf8_lossy).unwrap_or_default();
                refused(response.status().as_u16(), &body)
            }
            other => LvError::new(ErrorKind::ApiConnection, format!("the Realtime connection failed: {other}")),
        })
    };
    let (stream, _) = tokio::time::timeout(CONNECT_TIMEOUT, handshake).await.map_err(|_| {
        LvError::new(ErrorKind::Timeout, format!("no Realtime connection after {}s", CONNECT_TIMEOUT.as_secs()))
    })??;
    Ok(stream)
}

/// What a `response.done` says was used: text, audio and images in, text and audio out.
fn usage_of(u: &Value) -> Usage {
    let n = |p: &str| u.pointer(p).and_then(Value::as_u64).unwrap_or(0);
    let (prompt, completion) = (n("/input_tokens"), n("/output_tokens"));
    let cached_images = n("/input_token_details/cached_tokens_details/image_tokens");
    Usage {
        prompt_tokens: prompt,
        completion_tokens: completion,
        total_tokens: prompt + completion,
        cache_read_tokens: n("/input_token_details/cached_tokens"),
        audio_input_tokens: n("/input_token_details/audio_tokens"),
        cache_read_audio_tokens: n("/input_token_details/cached_tokens_details/audio_tokens"),
        image_input_tokens: n("/input_token_details/image_tokens").saturating_sub(cached_images),
        audio_output_tokens: n("/output_token_details/audio_tokens"),
        ..Default::default()
    }
}

fn error_event(code: &str, message: &str) -> Message {
    Message::Text(
        json!({"type": "error", "error": {"type": "invalid_request_error", "code": code, "message": message}})
            .to_string()
            .into(),
    )
}

struct Session {
    state: Arc<AppState>,
    auth: Arc<AuthContext>,
    meta: ExecMeta,
    model: String,
    presented: Option<String>,
    client_ip: Option<String>,
    started_at: DateTime<Utc>,
}

impl Session {
    async fn relay(self, client: WebSocket, upstream: Upstream) {
        let (mut to_provider, mut from_provider) = upstream.split();
        let (mut to_client, mut from_client) = client.split();
        // When each response began, for its record: the `response.create` that asked for it.
        let mut asked_at: Option<DateTime<Utc>> = None;
        let mut first_output: Option<DateTime<Utc>> = None;
        // Why the session may go no further, found when a response finished.
        let mut refused: Option<LvError> = None;
        loop {
            tokio::select! {
                message = from_client.next() => match message {
                    Some(Ok(Message::Text(text))) => {
                        let creates = serde_json::from_str::<Value>(text.as_str())
                            .is_ok_and(|v| v.get("type").and_then(Value::as_str) == Some("response.create"));
                        if creates {
                            if let Err(e) = self.still_allowed().await {
                                let _ = to_client.send(error_event(e.kind.code(), &e.message)).await;
                                if e.kind == ErrorKind::Authentication {
                                    break;
                                }
                                continue;
                            }
                            asked_at.get_or_insert_with(Utc::now);
                        }
                        if to_provider.send(tungstenite::Message::Text(text.to_string().into())).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Binary(data))) => {
                        if to_provider.send(tungstenite::Message::Binary(data)).await.is_err() {
                            break;
                        }
                    }
                    // Each side answers its own pings.
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => {
                        let _ = to_provider.send(tungstenite::Message::Close(None)).await;
                        break;
                    }
                },
                message = from_provider.next() => match message {
                    Some(Ok(tungstenite::Message::Text(text))) => {
                        if let Ok(event) = serde_json::from_str::<Value>(text.as_str()) {
                            match event.get("type").and_then(Value::as_str) {
                                Some("response.done") => {
                                    let used = self.record(&event, asked_at.take(), first_output.take()).await;
                                    refused = self.may_go_on(used).await.err();
                                }
                                Some(t) if t.ends_with(".delta") => {
                                    first_output.get_or_insert_with(Utc::now);
                                }
                                _ => {}
                            }
                        }
                        if to_client.send(Message::Text(text.to_string().into())).await.is_err() {
                            break;
                        }
                        if let Some(e) = refused.take() {
                            let _ = to_client.send(error_event(e.kind.code(), &e.message)).await;
                            let frame = CloseFrame { code: 1008, reason: "no further responses are allowed".into() };
                            let _ = to_client.send(Message::Close(Some(frame))).await;
                            let _ = to_provider.send(tungstenite::Message::Close(None)).await;
                            break;
                        }
                    }
                    Some(Ok(tungstenite::Message::Binary(data))) => {
                        if to_client.send(Message::Binary(data)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(tungstenite::Message::Close(frame))) => {
                        let frame = frame.map(|f| CloseFrame { code: f.code.into(), reason: f.reason.to_string().into() });
                        let _ = to_client.send(Message::Close(frame)).await;
                        break;
                    }
                    Some(Ok(_)) => {}
                    None | Some(Err(_)) => {
                        let frame = CloseFrame { code: 1011, reason: "the provider's connection ended".into() };
                        let _ = to_client.send(Message::Close(Some(frame))).await;
                        break;
                    }
                },
            }
        }
        // Releases what the last check held (its parallel slot); each response settled its own tokens.
        crate::rate_limits::settle(self.state.clone(), self.auth.clone(), 0).await;
    }

    /// After each response: settles its tokens and what the last check held against the key's rate
    /// limits, then checks the key, its budgets and rate limits again for the next response, which
    /// the provider may begin on its own. The check counts as a request and holds a parallel slot.
    async fn may_go_on(&self, tokens: u64) -> Result<(), LvError> {
        crate::rate_limits::settle(self.state.clone(), self.auth.clone(), tokens).await;
        self.still_allowed().await?;
        let access = self.auth.model_access();
        crate::rate_limits::check(&self.state, &self.auth, access.public_name(&self.model), None).await
    }

    /// Whether the key still works and its budgets still allow another response.
    async fn still_allowed(&self) -> Result<(), LvError> {
        if let Some(presented) = &self.presented {
            auth::authenticate(&self.state, presented, None).await?;
        }
        crate::budgets::check(&self.state, &self.auth, &self.model, self.auth.model_access()).await?;
        Ok(())
    }

    /// Records one response, costs it and counts it against budgets. Answers its tokens.
    async fn record(&self, event: &Value, asked_at: Option<DateTime<Utc>>, first_output: Option<DateTime<Utc>>) -> u64 {
        let response = event.get("response").unwrap_or(&Value::Null);
        let usage = response.get("usage").filter(|u| u.is_object()).map(usage_of).unwrap_or_default();
        let cost = self.state.engine.cost(&self.meta, &usage, &CostContext::default()).map(CostBreakdown::normalized);
        let status = match response.get("status").and_then(Value::as_str) {
            Some("completed") | None => "success",
            Some("cancelled") => "client_disconnected",
            Some("incomplete") => "success",
            Some(_) => "error",
        };
        let error_code = response
            .pointer("/status_details/error/code")
            .or_else(|| response.pointer("/status_details/reason"))
            .and_then(Value::as_str)
            .filter(|_| status == "error")
            .map(String::from);
        let (provider, upstream) = self.state.engine.deployment_target(&self.meta).unzip();
        let details = self.auth.note.snapshot();
        let event = UsageEvent {
            request_id: Uuid::now_v7(),
            started_at: asked_at.unwrap_or(self.started_at),
            first_token_at: first_output,
            ended_at: Utc::now(),
            call_type: "realtime".into(),
            status: status.into(),
            http_status: 200,
            error_code,
            api_key_id: self.auth.key_id,
            user_id: self.auth.user_id,
            team_id: self.auth.team_id,
            project_id: self.auth.project_id,
            organization_id: self.auth.organization_id,
            end_user: details.end_user.clone(),
            requested_model: Some(self.model.clone()),
            model_group: Some(self.meta.model_group.clone()).filter(|g| !g.is_empty()),
            deployment_id: Some(self.meta.deployment_id.clone()).filter(|d| !d.is_empty()),
            provider: provider.clone(),
            upstream_model: upstream,
            attempts: self.meta.attempts,
            fallbacks: self.meta.fallbacks.clone(),
            prompt_tokens: usage.prompt_tokens,
            completion_tokens: usage.completion_tokens,
            cache_read_tokens: usage.cache_read_tokens,
            cost: cost.as_ref().map(|c| c.total),
            cost_breakdown: cost.as_ref().map(|c| json!(c)),
            stream: true,
            tags: details.tags.clone(),
            client_ip: self.client_ip.clone(),
            access_groups: details.access_groups.clone(),
            ..Default::default()
        };
        if let Some(metrics) = &self.state.metrics {
            metrics.observe(&event, Duration::ZERO);
        }
        if let Some(pipeline) = &self.state.usage
            && !details.not_recorded
        {
            pipeline.emit(event);
        }
        let total = cost.map(|c| c.total).unwrap_or_default();
        crate::budgets::record(self.state.clone(), self.auth.clone(), Some(self.meta.clone()), provider, total).await;
        usage.total_tokens
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_response_done_says_what_was_used() {
        let u = json!({
            "total_tokens": 300, "input_tokens": 200, "output_tokens": 100,
            "input_token_details": {"cached_tokens": 50, "text_tokens": 80, "audio_tokens": 100, "image_tokens": 20,
                "cached_tokens_details": {"text_tokens": 20, "audio_tokens": 25, "image_tokens": 5}},
            "output_token_details": {"text_tokens": 30, "audio_tokens": 70}
        });
        let usage = usage_of(&u);
        assert_eq!((usage.prompt_tokens, usage.completion_tokens, usage.total_tokens), (200, 100, 300));
        assert_eq!((usage.cache_read_tokens, usage.audio_input_tokens, usage.cache_read_audio_tokens), (50, 100, 25));
        assert_eq!((usage.image_input_tokens, usage.audio_output_tokens), (15, 70));
    }

    #[test]
    fn the_key_can_come_as_a_subprotocol() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "sec-websocket-protocol",
            "realtime, openai-insecure-api-key.sk-abc, openai-beta.realtime-v1".parse().unwrap(),
        );
        assert_eq!(key_in_protocols(&headers), Some("sk-abc"));
        headers.insert("sec-websocket-protocol", "realtime".parse().unwrap());
        assert_eq!(key_in_protocols(&headers), None);
    }

    #[test]
    fn refusals_are_told_apart_for_routing() {
        assert_eq!(refused(401, "").kind, ErrorKind::Authentication);
        assert_eq!(refused(429, "").kind, ErrorKind::RateLimit);
        assert_eq!(refused(503, "").kind, ErrorKind::ServiceUnavailable);
        let e = refused(404, r#"{"error": {"message": "no such deployment"}}"#);
        assert_eq!(e.kind, ErrorKind::NotFound);
        assert!(e.message.contains("no such deployment"));
    }
}
