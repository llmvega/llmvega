//! OpenAI files and batches. A batch moves from `validating` to `in_progress` to `completed` one
//! step each time it is looked at, and then has a results file: each request answered with an echo
//! of its last message and word-count usage, except those whose model has `fail` in it, which go to
//! an errors file. Cancelling moves it to `cancelling`, then `cancelled`.

use std::sync::Arc;

use axum::{
    Json,
    body::Bytes,
    extract::{Multipart, Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};

use crate::MockState;

fn authorized(state: &MockState, headers: &HeaderMap) -> bool {
    let bearer =
        headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer "));
    let azure = headers.get("api-key").and_then(|v| v.to_str().ok());
    bearer == Some(state.api_key.as_str()) || azure == Some(state.api_key.as_str())
}

fn refused() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({"error": {"message": "Incorrect API key provided", "code": "invalid_api_key"}})),
    )
        .into_response()
}

pub(crate) async fn upload(State(state): State<Arc<MockState>>, headers: HeaderMap, mut form: Multipart) -> Response {
    if !authorized(&state, &headers) {
        return refused();
    }
    let (mut purpose, mut data, mut fields) = (String::new(), Vec::new(), Vec::new());
    while let Ok(Some(field)) = form.next_field().await {
        let name = field.name().unwrap_or_default().to_string();
        fields.push(name.clone());
        match name.as_str() {
            "purpose" => purpose = field.text().await.unwrap_or_default(),
            "file" => data = field.bytes().await.map(|b| b.to_vec()).unwrap_or_default(),
            _ => {}
        }
    }
    if fields.iter().any(|f| f != "purpose" && f != "file") {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": {"message": format!("unexpected fields {fields:?}")}})))
            .into_response();
    }
    let mut files = state.files.lock().unwrap();
    let id = format!("file-mock{}", files.len() + 1);
    let bytes = data.len();
    files.insert(id.clone(), data);
    Json(json!({"id": id, "object": "file", "bytes": bytes, "purpose": purpose, "status": "processed"})).into_response()
}

pub(crate) async fn content(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if !authorized(&state, &headers) {
        return refused();
    }
    match state.files.lock().unwrap().get(&id) {
        Some(data) => ([(header::CONTENT_TYPE, "application/jsonl")], data.clone()).into_response(),
        None => (StatusCode::NOT_FOUND, Json(json!({"error": {"message": "no such file"}}))).into_response(),
    }
}

pub(crate) async fn create(State(state): State<Arc<MockState>>, headers: HeaderMap, body: Bytes) -> Response {
    if !authorized(&state, &headers) {
        return refused();
    }
    let Ok(body) = serde_json::from_slice::<Value>(&body) else {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": {"message": "not JSON"}}))).into_response();
    };
    if body.get("model").is_some() {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": {"message": "Unrecognized request argument: model"}})))
            .into_response();
    }
    let input = body["input_file_id"].as_str().unwrap_or_default().to_string();
    let lines =
        state.files.lock().unwrap().get(&input).map(|d| String::from_utf8_lossy(d).lines().count()).unwrap_or(0);
    let mut batches = state.batches.lock().unwrap();
    let id = format!("batch_mock{}", batches.len() + 1);
    let batch = json!({
        "id": id, "object": "batch", "endpoint": body["endpoint"], "input_file_id": input, "status": "validating",
        "completion_window": body["completion_window"], "metadata": body.get("metadata"),
        "request_counts": {"total": lines, "completed": 0, "failed": 0},
    });
    batches.insert(id, batch.clone());
    Json(batch).into_response()
}

fn words(s: &str) -> u64 {
    s.split_whitespace().count() as u64
}

/// Answers every request of a batch's input file, into a results file and an errors file.
fn run(state: &MockState, batch: &mut Value) {
    let input = batch["input_file_id"].as_str().unwrap_or_default().to_string();
    let text =
        state.files.lock().unwrap().get(&input).map(|d| String::from_utf8_lossy(d).to_string()).unwrap_or_default();
    let (mut out, mut errors, mut ok, mut failed) = (String::new(), String::new(), 0, 0);
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let Ok(req) = serde_json::from_str::<Value>(line) else { continue };
        let model = req["body"]["model"].as_str().unwrap_or_default();
        let custom = &req["custom_id"];
        if model.contains("fail") {
            failed += 1;
            errors.push_str(&json!({"custom_id": custom, "response": {"status_code": 500, "body": {"error": {"message": "mock failure"}}}}).to_string());
            errors.push('\n');
            continue;
        }
        let said = req["body"]["messages"]
            .as_array()
            .and_then(|m| m.last())
            .and_then(|m| m["content"].as_str())
            .unwrap_or_default();
        let reply = format!("Echo: {said}");
        let usage = json!({"prompt_tokens": words(said).max(1), "completion_tokens": words(&reply), "total_tokens": words(said).max(1) + words(&reply)});
        let body = json!({"object": "chat.completion", "model": model, "choices": [{"index": 0, "message": {"role": "assistant", "content": reply}, "finish_reason": "stop"}], "usage": usage});
        ok += 1;
        out.push_str(&json!({"custom_id": custom, "response": {"status_code": 200, "body": body}}).to_string());
        out.push('\n');
    }
    let mut files = state.files.lock().unwrap();
    if ok > 0 {
        let id = format!("file-mock{}", files.len() + 1);
        files.insert(id.clone(), out.into_bytes());
        batch["output_file_id"] = json!(id);
    }
    if failed > 0 {
        let id = format!("file-mock{}", files.len() + 1);
        files.insert(id.clone(), errors.into_bytes());
        batch["error_file_id"] = json!(id);
    }
    batch["request_counts"] = json!({"total": ok + failed, "completed": ok, "failed": failed});
}

pub(crate) async fn get(State(state): State<Arc<MockState>>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    if !authorized(&state, &headers) {
        return refused();
    }
    let mut batch = match state.batches.lock().unwrap().get(&id) {
        Some(b) => b.clone(),
        None => return (StatusCode::NOT_FOUND, Json(json!({"error": {"message": "no such batch"}}))).into_response(),
    };
    let next = match batch["status"].as_str().unwrap_or_default() {
        "validating" => "in_progress",
        "in_progress" => "completed",
        "cancelling" => "cancelled",
        other => other,
    }
    .to_string();
    if next == "completed" && batch["status"] != "completed" {
        run(&state, &mut batch);
    }
    batch["status"] = json!(next);
    state.batches.lock().unwrap().insert(id, batch.clone());
    Json(batch).into_response()
}

pub(crate) async fn cancel(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if !authorized(&state, &headers) {
        return refused();
    }
    let mut batches = state.batches.lock().unwrap();
    let Some(batch) = batches.get_mut(&id) else {
        return (StatusCode::NOT_FOUND, Json(json!({"error": {"message": "no such batch"}}))).into_response();
    };
    batch["status"] = json!("cancelling");
    Json(batch.clone()).into_response()
}
