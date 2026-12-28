//! `/echo`: answers with exactly what arrived, for checking that a request was passed on as sent.
//! Any method and any path under it. A path ending `/stream` answers as an SSE stream whose last
//! event states usage; a path with `status-<code>` in it answers with that status and an error.

use std::time::Duration;

use axum::{
    Json,
    body::{Body, Bytes},
    http::{HeaderMap, Method, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};

pub(crate) async fn echo(method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Response {
    let path = uri.path().to_string();
    if let Some(code) = path.split('/').find_map(|s| s.strip_prefix("status-")).and_then(|c| c.parse::<u16>().ok()) {
        let status = StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        return (status, Json(json!({"error": {"message": "the service said no", "code": "said_no"}}))).into_response();
    }
    let seen: serde_json::Map<String, Value> = headers
        .iter()
        .map(|(k, v)| (k.to_string(), Value::String(v.to_str().unwrap_or_default().to_string())))
        .collect();
    let echoed = json!({
        "method": method.as_str(),
        "path": path,
        "query": uri.query(),
        "headers": seen,
        "body": String::from_utf8_lossy(&body),
        "usage": {"prompt_tokens": 2, "completion_tokens": 3, "total_tokens": 5},
    });
    if path.ends_with("/stream") {
        let events = vec![
            format!("data: {}\n\n", json!({"choices": [{"index": 0, "delta": {"content": "a b"}}]})),
            format!(
                "data: {}\n\n",
                json!({"choices": [], "usage": {"prompt_tokens": 4, "completion_tokens": 6, "total_tokens": 10}})
            ),
            "data: [DONE]\n\n".to_string(),
        ];
        let s = async_stream::stream! {
            for e in events {
                yield Ok::<Bytes, std::io::Error>(Bytes::from(e));
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        return Response::builder()
            .header(header::CONTENT_TYPE, "text/event-stream")
            .header("x-echo", "stream")
            .body(Body::from_stream(s))
            .unwrap();
    }
    ([("x-echo", "yes"), ("set-cookie", "session=upstream")], Json(echoed)).into_response()
}
