//! OpenAI's Videos API. A video moves from `queued` to `in_progress` to `completed` one step each
//! time it is looked at, or to `failed` when its prompt contains `fail`. Its content is a few bytes
//! naming it and the variant asked for. Requests come as JSON or as a form.

use std::{collections::HashMap, sync::Arc};

use axum::{
    Json,
    body::Bytes,
    extract::{FromRequest, Multipart, Path, Query, Request, State},
    http::{HeaderMap, header},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};

use crate::{
    MockState,
    cloud::{json_error, openai_gate},
};

fn missing(id: &str) -> Response {
    json_error(404, json!({"error": {"message": format!("no video {id}"), "code": "not_found"}}))
}

fn new_video(state: &MockState, model: &str, prompt: &str, seconds: &str, size: &str, remixed: Option<&str>) -> Value {
    let mut videos = state.videos.lock().unwrap();
    let id = format!("video_mock{}", videos.len() + 1);
    let video = json!({
        "id": id, "object": "video", "model": model, "status": "queued", "progress": 0,
        "created_at": 1_760_000_000, "seconds": seconds, "size": size, "prompt": prompt,
        "remixed_from_video_id": remixed, "error": null,
    });
    videos.insert(id, video.clone());
    video
}

pub(crate) async fn create(State(state): State<Arc<MockState>>, request: Request) -> Response {
    let headers = request.headers().clone();
    let is_form = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.starts_with("multipart/form-data"));
    let mut body = serde_json::Map::new();
    if is_form {
        let Ok(mut form) = Multipart::from_request(request, &()).await else {
            return json_error(400, json!({"error": {"message": "invalid form"}}));
        };
        while let Ok(Some(field)) = form.next_field().await {
            let name = field.name().unwrap_or_default().to_string();
            if let Some(filename) = field.file_name().map(String::from) {
                let n = field.bytes().await.map(|b| b.len()).unwrap_or(0);
                body.insert(name, json!({"filename": filename, "bytes": n}));
            } else {
                body.insert(name, json!(field.text().await.unwrap_or_default()));
            }
        }
    } else {
        let bytes = Bytes::from_request(request, &()).await.unwrap_or_default();
        if let Ok(Value::Object(o)) = serde_json::from_slice(&bytes) {
            body = o;
        }
    }
    let body = Value::Object(body);
    let model = match openai_gate(&state, "/v1/videos", &headers, &body) {
        Ok(m) => m,
        Err(r) => return *r,
    };
    let text = |k: &str, d: &str| body.get(k).and_then(Value::as_str).unwrap_or(d).to_string();
    Json(new_video(&state, &model, &text("prompt", ""), &text("seconds", "4"), &text("size", "720x1280"), None))
        .into_response()
}

pub(crate) async fn get(State(state): State<Arc<MockState>>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    if openai_gate(&state, &format!("/v1/videos/{id}"), &headers, &json!({})).is_err() {
        return json_error(401, json!({"error": {"message": "Incorrect API key provided"}}));
    }
    let mut videos = state.videos.lock().unwrap();
    let Some(v) = videos.get_mut(&id) else { return missing(&id) };
    let failing = v["prompt"].as_str().unwrap_or_default().contains("fail");
    match v["status"].as_str().unwrap_or_default() {
        "queued" => {
            v["status"] = json!("in_progress");
            v["progress"] = json!(50);
        }
        "in_progress" if failing => {
            v["status"] = json!("failed");
            v["error"] = json!({"code": "moderation_blocked", "message": "the prompt was refused"});
        }
        "in_progress" => {
            v["status"] = json!("completed");
            v["progress"] = json!(100);
            v["completed_at"] = json!(1_760_000_100);
        }
        _ => {}
    }
    Json(v.clone()).into_response()
}

pub(crate) async fn content(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if openai_gate(&state, &format!("/v1/videos/{id}/content"), &headers, &json!({"_query": q})).is_err() {
        return json_error(401, json!({"error": {"message": "Incorrect API key provided"}}));
    }
    let videos = state.videos.lock().unwrap();
    let Some(v) = videos.get(&id) else { return missing(&id) };
    if v["status"] != "completed" {
        return json_error(400, json!({"error": {"message": "the video is not ready"}}));
    }
    let variant = q.get("variant").map_or("video", String::as_str);
    let content_type = if variant == "video" { "video/mp4" } else { "image/webp" };
    ([(header::CONTENT_TYPE, content_type)], format!("MOCKVIDEO {id} {variant}")).into_response()
}

pub(crate) async fn remix(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    if openai_gate(&state, &format!("/v1/videos/{id}/remix"), &headers, &body).is_err() {
        return json_error(401, json!({"error": {"message": "Incorrect API key provided"}}));
    }
    let Some(from) = state.videos.lock().unwrap().get(&id).cloned() else { return missing(&id) };
    let text = |k: &str| from[k].as_str().unwrap_or_default().to_string();
    let prompt = body["prompt"].as_str().unwrap_or_default();
    Json(new_video(&state, &text("model"), prompt, &text("seconds"), &text("size"), Some(&id))).into_response()
}

pub(crate) async fn delete(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if openai_gate(&state, &format!("/v1/videos/{id}"), &headers, &json!({"_delete": true})).is_err() {
        return json_error(401, json!({"error": {"message": "Incorrect API key provided"}}));
    }
    if state.videos.lock().unwrap().remove(&id).is_none() {
        return missing(&id);
    }
    Json(json!({"id": id, "object": "video.deleted", "deleted": true})).into_response()
}
