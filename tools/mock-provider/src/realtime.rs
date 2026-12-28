//! The Realtime API: `/v1/realtime?model=` (OpenAI) and `/openai/realtime?api-version=&deployment=`
//! (Azure). A model named `mock-fail-<status>` refuses the connection with that status. Once open:
//! `session.created` first, saying what the connection arrived with; `session.update` is answered
//! with `session.updated`; `response.create` with `response.created`, a text delta and a
//! `response.done` stating usage; binary messages come back as they are.

use std::sync::Arc;

use axum::{
    Json,
    extract::{
        State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::{HeaderMap, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};

use crate::MockState;

/// What each response uses: 20 in (8 text, 12 audio; 4 cached, 2 of them audio), 10 out (3 text, 7 audio).
pub fn usage() -> Value {
    json!({
        "total_tokens": 30, "input_tokens": 20, "output_tokens": 10,
        "input_token_details": {"cached_tokens": 4, "text_tokens": 8, "audio_tokens": 12, "image_tokens": 0,
            "cached_tokens_details": {"text_tokens": 2, "audio_tokens": 2, "image_tokens": 0}},
        "output_token_details": {"text_tokens": 3, "audio_tokens": 7}
    })
}

pub(crate) async fn realtime(
    State(state): State<Arc<MockState>>,
    uri: Uri,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let query: Vec<(String, String)> = uri
        .query()
        .unwrap_or_default()
        .split('&')
        .filter_map(|p| p.split_once('=').map(|(k, v)| (k.to_string(), v.to_string())))
        .collect();
    let get = |k: &str| query.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    let azure = uri.path().starts_with("/openai/");
    let model = if azure { get("deployment") } else { get("model") }.unwrap_or_default();
    state.record("/realtime", &headers, &json!({"model": model, "query": uri.query(), "path": uri.path()}));
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).map(String::from);
    let allowed = if azure {
        get("api-version").is_some() && header("api-key").as_deref() == Some(state.api_key.as_str())
    } else {
        header(header::AUTHORIZATION.as_str()) == Some(format!("Bearer {}", state.api_key))
    };
    if !allowed {
        return (StatusCode::UNAUTHORIZED, Json(json!({"error": {"message": "Incorrect API key provided"}})))
            .into_response();
    }
    if let Some(code) = model.strip_prefix("mock-fail-").and_then(|c| c.parse::<u16>().ok()) {
        let status = StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        return (status, Json(json!({"error": {"message": "mock refusal"}}))).into_response();
    }
    let arrived = json!({"model": model, "beta": header("openai-beta"), "intent": get("intent")});
    ws.on_upgrade(move |socket| session(socket, arrived))
}

async fn session(mut socket: WebSocket, arrived: Value) {
    let created = json!({"type": "session.created", "session": arrived});
    if socket.send(Message::Text(created.to_string().into())).await.is_err() {
        return;
    }
    let mut n = 0;
    while let Some(Ok(message)) = socket.recv().await {
        let replies: Vec<Value> = match &message {
            Message::Text(text) => {
                let event: Value = serde_json::from_str(text.as_str()).unwrap_or(Value::Null);
                match event.get("type").and_then(Value::as_str) {
                    Some("session.update") => vec![json!({"type": "session.updated"})],
                    Some("response.create") => {
                        n += 1;
                        let id = format!("resp_mock{n}");
                        vec![
                            json!({"type": "response.created", "response": {"id": id, "status": "in_progress"}}),
                            json!({"type": "response.output_text.delta", "response_id": id, "delta": "Echo"}),
                            json!({"type": "response.done", "response": {"id": id, "status": "completed", "usage": usage()}}),
                        ]
                    }
                    _ => vec![json!({"type": "error", "error": {"message": "unknown event"}})],
                }
            }
            Message::Binary(data) => {
                if socket.send(Message::Binary(data.clone())).await.is_err() {
                    return;
                }
                continue;
            }
            Message::Close(_) => return,
            _ => continue,
        };
        for reply in replies {
            if socket.send(Message::Text(reply.to_string().into())).await.is_err() {
                return;
            }
        }
    }
}
