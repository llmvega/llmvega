//! WebSocket mode for the Responses API (`GET /v1/responses`).
//!
//! The client sends `response.create` messages and receives the same events a streaming request
//! would, as text frames. Each message goes through everything an HTTP request does, and the
//! caller's credential is checked again each time, so a key blocked mid-connection stops there. One
//! response runs at a time, and a connection lasts at most an hour, as with OpenAI's.

use std::{sync::Arc, time::Duration};

use axum::{
    Extension,
    body::Bytes,
    extract::{
        State, WebSocketUpgrade,
        ws::{CloseFrame, Message, WebSocket, close_code},
    },
    http::{HeaderMap, Uri},
    response::Response,
};
use bytes::BytesMut;
use futures::StreamExt;
use lv_types::{ErrorKind, LvError};
use serde_json::{Value, json};

use crate::{AppState, AuthContext, auth, handlers};

const MAX_MESSAGE_BYTES: usize = 32 * 1024 * 1024;
const MAX_CONNECTION: Duration = Duration::from_secs(3600);

pub(crate) async fn upgrade(
    State(state): State<Arc<AppState>>,
    Extension(ctx): Extension<Arc<AuthContext>>,
    headers: HeaderMap,
    uri: Uri,
    ws: WebSocketUpgrade,
) -> Response {
    let presented =
        auth::presented_key(&headers, &state.key_headers).map(String::from).or_else(|| auth::query_key(uri.query()));
    ws.max_message_size(MAX_MESSAGE_BYTES).on_upgrade(move |socket| async move {
        let served = tokio::time::timeout(MAX_CONNECTION, serve(socket, state, ctx, presented));
        if served.await.is_err() {
            tracing::debug!("closing a Responses WebSocket at its time limit");
        }
    })
}

fn error_event(status: u16, error: &Value) -> String {
    json!({"type": "error", "status": status, "error": error.get("error").unwrap_or(error)}).to_string()
}

fn lv_error_event(e: &LvError) -> String {
    error_event(e.status(), &e.to_openai_body())
}

/// The request a message asks for: its fields, or those of a `response` object if it has one.
fn request_body(message: &Value) -> Result<Value, LvError> {
    if message.get("type").and_then(Value::as_str) != Some("response.create") {
        return Err(LvError::bad_request("only `response.create` messages are accepted").with_param("type"));
    }
    let mut body = match message.get("response") {
        Some(inner @ Value::Object(_)) => inner.clone(),
        _ => message.clone(),
    };
    let fields = body.as_object_mut().ok_or_else(|| LvError::bad_request("the message must be an object"))?;
    fields.remove("type");
    if fields.get("generate").and_then(Value::as_bool) == Some(false) {
        return Err(LvError::bad_request("`generate: false` is not supported").with_param("generate"));
    }
    fields.remove("generate");
    fields.insert("stream".into(), json!(true));
    Ok(body)
}

/// Who is calling now. The context from the upgrade holds for what was not presented as a credential.
async fn current_caller(
    state: &AppState,
    ctx: &Arc<AuthContext>,
    presented: Option<&str>,
) -> Result<Arc<AuthContext>, LvError> {
    let Some(presented) = presented else {
        let expired = ctx.valid_until.is_some_and(|until| until <= chrono::Utc::now());
        return if expired {
            Err(LvError::new(ErrorKind::Authentication, "this credential has expired"))
        } else {
            let mut fresh = (**ctx).clone();
            fresh.note = Arc::default();
            Ok(Arc::new(fresh))
        };
    };
    let mut fresh = auth::authenticate(state, presented, None).await?;
    fresh.end_user = ctx.end_user.clone();
    fresh.note = Arc::default();
    Ok(Arc::new(fresh))
}

async fn serve(mut socket: WebSocket, state: Arc<AppState>, ctx: Arc<AuthContext>, presented: Option<String>) {
    while let Some(Ok(message)) = socket.recv().await {
        let text = match message {
            Message::Text(text) => text,
            Message::Close(_) => return,
            Message::Binary(_) => {
                let e = LvError::bad_request("messages must be text");
                if socket.send(Message::Text(lv_error_event(&e).into())).await.is_err() {
                    return;
                }
                continue;
            }
            _ => continue,
        };
        let caller = match current_caller(&state, &ctx, presented.as_deref()).await {
            Ok(caller) => caller,
            Err(e) => {
                let _ = socket.send(Message::Text(lv_error_event(&e).into())).await;
                let reason = "credential no longer valid".into();
                let _ = socket.send(Message::Close(Some(CloseFrame { code: close_code::POLICY, reason }))).await;
                return;
            }
        };
        let parsed = serde_json::from_str::<Value>(text.as_str())
            .map_err(|e| LvError::bad_request(format!("the message is not valid JSON: {e}")))
            .and_then(|message| request_body(&message));
        let body = match parsed {
            Ok(body) => body,
            Err(e) => {
                if socket.send(Message::Text(lv_error_event(&e).into())).await.is_err() {
                    return;
                }
                continue;
            }
        };
        let response = crate::metering::around(
            state.clone(),
            caller.clone(),
            crate::metering::Kind::Responses,
            None,
            &HeaderMap::new(),
            handlers::responses(
                State(state.clone()),
                Extension(caller),
                HeaderMap::new(),
                Bytes::from(serde_json::to_vec(&body).unwrap_or_default()),
            ),
        )
        .await;
        if !relay(&mut socket, response).await {
            return;
        }
    }
}

/// Sends a response's events to the client. Answers whether the connection is still worth keeping.
async fn relay(socket: &mut WebSocket, response: Response) -> bool {
    let status = response.status();
    let mut body = response.into_body().into_data_stream();
    if !status.is_success() {
        let mut bytes = BytesMut::new();
        while let Some(Ok(chunk)) = body.next().await {
            bytes.extend_from_slice(&chunk);
        }
        let error = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({"message": "the request failed"}));
        return socket.send(Message::Text(error_event(status.as_u16(), &error).into())).await.is_ok();
    }
    let mut buffer = BytesMut::new();
    loop {
        tokio::select! {
            chunk = body.next() => {
                let Some(chunk) = chunk else { return true };
                let Ok(chunk) = chunk else {
                    let e = LvError::new(ErrorKind::ServiceUnavailable, "the response stream failed");
                    return socket.send(Message::Text(lv_error_event(&e).into())).await.is_ok();
                };
                buffer.extend_from_slice(&chunk);
                while let Some(end) = buffer.windows(2).position(|w| w == b"\n\n") {
                    let frame = buffer.split_to(end + 2);
                    for event in events_in(&frame) {
                        if socket.send(Message::Text(event.into())).await.is_err() {
                            return false;
                        }
                    }
                }
            }
            // Dropping the stream on the way out stops the upstream request.
            incoming = socket.recv() => match incoming {
                Some(Ok(Message::Text(_))) => {
                    let e = LvError::bad_request("a response is already in progress on this connection");
                    if socket.send(Message::Text(lv_error_event(&e).into())).await.is_err() {
                        return false;
                    }
                }
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return false,
                Some(Ok(_)) => {}
            }
        }
    }
}

/// The JSON events in one SSE frame.
fn events_in(frame: &[u8]) -> Vec<String> {
    let Ok(text) = std::str::from_utf8(frame) else {
        return vec![];
    };
    text.lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .map(str::trim)
        .filter(|data| !data.is_empty() && *data != "[DONE]")
        .map(String::from)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_become_streaming_requests() {
        let body = request_body(&json!({"type": "response.create", "model": "m", "input": "hi"})).unwrap();
        assert_eq!(body, json!({"model": "m", "input": "hi", "stream": true}));
        let nested =
            request_body(&json!({"type": "response.create", "response": {"model": "m", "stream": false}})).unwrap();
        assert_eq!(nested, json!({"model": "m", "stream": true}));
        assert!(request_body(&json!({"type": "response.cancel"})).is_err());
        assert!(request_body(&json!({"type": "response.create", "generate": false})).is_err());
    }

    #[test]
    fn frames_yield_their_events() {
        assert_eq!(events_in(b"event: a\ndata: {\"x\":1}\n\n"), vec!["{\"x\":1}"]);
        assert!(events_in(b"data: [DONE]\n\n").is_empty());
        assert!(events_in(b": comment\n\n").is_empty());
    }
}
