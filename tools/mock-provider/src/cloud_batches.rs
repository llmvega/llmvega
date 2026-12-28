//! Mock batch APIs under `/cloud-batches/<provider>`: Anthropic's Message Batches, Bedrock batch
//! inference with an S3 bucket, and Vertex AI batch prediction with a Cloud Storage bucket. A job
//! ends as soon as it is first looked at, unless it was cancelled first. A request whose last
//! message says "fail" fails; any other is answered with its text echoed. Requests are recorded
//! under their own paths.

use std::sync::{Arc, atomic::AtomicU64, atomic::Ordering};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use serde_json::{Value, json};

use super::MockState;

type St = State<Arc<MockState>>;

static NEXT: AtomicU64 = AtomicU64::new(1);

fn next() -> u64 {
    NEXT.fetch_add(1, Ordering::Relaxed)
}

pub(crate) fn router() -> Router<Arc<MockState>> {
    Router::new()
        .route("/anthropic/v1/messages/batches", post(anthropic_create))
        .route("/anthropic/v1/messages/batches/{id}", get(anthropic_get))
        .route("/anthropic/v1/messages/batches/{id}/cancel", post(anthropic_cancel))
        .route("/anthropic/v1/messages/batches/{id}/results", get(anthropic_results))
        .route("/s3/{bucket}/{*key}", put(s3_put).get(s3_get))
        .route("/bedrock/model-invocation-job", post(bedrock_create))
        .route("/bedrock/model-invocation-job/{arn}", get(bedrock_get))
        .route("/bedrock/model-invocation-job/{arn}/stop", post(bedrock_stop))
        .route("/gcs/upload/storage/v1/b/{bucket}/o", post(gcs_upload))
        .route("/gcs/storage/v1/b/{bucket}/o", get(gcs_list))
        .route("/gcs/storage/v1/b/{bucket}/o/{name}", get(gcs_get))
        .route("/vertex/v1/projects/{project}/locations/{location}/batchPredictionJobs", post(vertex_create))
        .route(
            "/vertex/v1/projects/{project}/locations/{location}/batchPredictionJobs/{id}",
            get(vertex_get).post(vertex_cancel),
        )
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
    headers.get(name).and_then(|v| v.to_str().ok()).unwrap_or_default()
}

fn error(status: u16, body: Value) -> Response {
    (StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST), Json(body)).into_response()
}

fn signed_for(headers: &HeaderMap, service: &str) -> bool {
    let auth = header_str(headers, "authorization");
    auth.starts_with("AWS4-HMAC-SHA256 ") && auth.contains(&format!("/{service}/aws4_request"))
}

fn bearer_ok(state: &MockState, headers: &HeaderMap) -> bool {
    header_str(headers, "authorization") == format!("Bearer {}", state.api_key)
}

/// The text of a request's last message, in any of the three shapes.
fn last_text(request: &Value) -> String {
    let last = request["messages"]
        .as_array()
        .and_then(|m| m.last())
        .or_else(|| request["contents"].as_array().and_then(|c| c.last()))
        .cloned()
        .unwrap_or(Value::Null);
    match &last["content"] {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts.iter().filter_map(|p| p["text"].as_str()).collect(),
        _ => last["parts"].as_array().into_iter().flatten().filter_map(|p| p["text"].as_str()).collect(),
    }
}

fn anthropic_message(text: &str) -> Value {
    json!({
        "id": format!("msg_{}", next()), "type": "message", "role": "assistant", "model": "claude-mock",
        "content": [{"type": "text", "text": format!("echo: {text}")}],
        "stop_reason": "end_turn", "usage": {"input_tokens": 10, "output_tokens": 5},
    })
}

fn lines_of(data: &[u8]) -> Vec<Value> {
    String::from_utf8_lossy(data).lines().filter_map(|l| serde_json::from_str(l).ok()).collect()
}

fn jsonl(lines: &[Value]) -> Vec<u8> {
    lines.iter().flat_map(|l| serde_json::to_vec(l).unwrap_or_default().into_iter().chain(*b"\n")).collect()
}

// Anthropic -----------------------------------------------------------------------------------

async fn anthropic_create(State(state): St, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    state.record("/cloud-batches/anthropic/create", &headers, &body);
    if header_str(&headers, "x-api-key") != state.api_key {
        return error(
            401,
            json!({"type": "error", "error": {"type": "authentication_error", "message": "invalid x-api-key"}}),
        );
    }
    let requests = body["requests"].as_array().cloned().unwrap_or_default();
    let bad_id = requests.iter().filter_map(|r| r["custom_id"].as_str()).find(|id| {
        id.is_empty() || id.len() > 64 || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    });
    if let Some(id) = bad_id {
        return error(
            400,
            json!({"type": "error", "error": {"type": "invalid_request_error", "message": format!("bad custom_id {id}")}}),
        );
    }
    let id = format!("msgbatch_{}", next());
    let batch = json!({
        "id": id, "type": "message_batch", "processing_status": "in_progress", "cancel_initiated_at": null,
        "request_counts": {"processing": requests.len(), "succeeded": 0, "errored": 0, "canceled": 0, "expired": 0},
        "requests": requests,
    });
    state.batches.lock().unwrap().insert(id.clone(), batch.clone());
    Json(without_requests(batch)).into_response()
}

fn without_requests(mut batch: Value) -> Value {
    if let Some(o) = batch.as_object_mut() {
        o.remove("requests");
    }
    batch
}

/// Ends the batch: every request is settled, or cancelled if a cancel came first.
fn anthropic_end(batch: &mut Value) {
    if batch["processing_status"] == "ended" {
        return;
    }
    let requests = batch["requests"].as_array().cloned().unwrap_or_default();
    let cancelled = !batch["cancel_initiated_at"].is_null();
    let failing = requests.iter().filter(|r| last_text(&r["params"]).contains("fail")).count();
    let (succeeded, errored, canceled) =
        if cancelled { (0, 0, requests.len()) } else { (requests.len() - failing, failing, 0) };
    batch["processing_status"] = json!("ended");
    batch["request_counts"] =
        json!({"processing": 0, "succeeded": succeeded, "errored": errored, "canceled": canceled, "expired": 0});
    batch["results_url"] = json!("https://elsewhere.invalid/results");
}

async fn anthropic_get(State(state): St, Path(id): Path<String>, headers: HeaderMap) -> Response {
    state.record("/cloud-batches/anthropic/get", &headers, &json!({"id": id}));
    let mut batches = state.batches.lock().unwrap();
    let Some(batch) = batches.get_mut(&id) else {
        return error(404, json!({"type": "error", "error": {"type": "not_found_error", "message": "no such batch"}}));
    };
    anthropic_end(batch);
    Json(without_requests(batch.clone())).into_response()
}

async fn anthropic_cancel(State(state): St, Path(id): Path<String>, headers: HeaderMap) -> Response {
    state.record("/cloud-batches/anthropic/cancel", &headers, &json!({"id": id}));
    let mut batches = state.batches.lock().unwrap();
    let Some(batch) = batches.get_mut(&id) else {
        return error(404, json!({"type": "error", "error": {"type": "not_found_error", "message": "no such batch"}}));
    };
    batch["processing_status"] = json!("canceling");
    batch["cancel_initiated_at"] = json!("2026-11-21T00:00:00Z");
    Json(without_requests(batch.clone())).into_response()
}

async fn anthropic_results(State(state): St, Path(id): Path<String>, headers: HeaderMap) -> Response {
    state.record("/cloud-batches/anthropic/results", &headers, &json!({"id": id}));
    if header_str(&headers, "x-api-key") != state.api_key {
        return error(
            401,
            json!({"type": "error", "error": {"type": "authentication_error", "message": "invalid x-api-key"}}),
        );
    }
    let batches = state.batches.lock().unwrap();
    let Some(batch) = batches.get(&id).filter(|b| b["processing_status"] == "ended") else {
        return error(404, json!({"type": "error", "error": {"type": "not_found_error", "message": "no results yet"}}));
    };
    let cancelled = !batch["cancel_initiated_at"].is_null();
    // Results come back in no particular order; here, the last first.
    let lines: Vec<Value> = batch["requests"]
        .as_array()
        .into_iter()
        .flatten()
        .rev()
        .map(|r| {
            let text = last_text(&r["params"]);
            let result = if cancelled {
                json!({"type": "canceled"})
            } else if text.contains("fail") {
                json!({"type": "errored", "error": {"type": "error", "error": {"type": "invalid_request_error", "message": "the mock was asked to fail"}}})
            } else {
                json!({"type": "succeeded", "message": anthropic_message(&text)})
            };
            json!({"custom_id": r["custom_id"], "result": result})
        })
        .collect();
    jsonl(&lines).into_response()
}

// Bedrock and S3 ------------------------------------------------------------------------------

async fn s3_put(
    State(state): St,
    Path((bucket, key)): Path<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    state.record("/cloud-batches/s3/put", &headers, &json!({"bucket": bucket, "key": key}));
    if !signed_for(&headers, "s3") || header_str(&headers, "x-amz-content-sha256").len() != 64 {
        return error(403, json!({"Code": "SignatureDoesNotMatch"}));
    }
    state.files.lock().unwrap().insert(format!("s3://{bucket}/{key}"), body.to_vec());
    StatusCode::OK.into_response()
}

async fn s3_get(State(state): St, Path((bucket, key)): Path<(String, String)>, headers: HeaderMap) -> Response {
    state.record("/cloud-batches/s3/get", &headers, &json!({"bucket": bucket, "key": key}));
    if !signed_for(&headers, "s3") {
        return error(403, json!({"Code": "SignatureDoesNotMatch"}));
    }
    match state.files.lock().unwrap().get(&format!("s3://{bucket}/{key}")) {
        Some(data) => data.clone().into_response(),
        None => error(404, json!({"Code": "NoSuchKey"})),
    }
}

async fn bedrock_create(State(state): St, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    state.record("/cloud-batches/bedrock/create", &headers, &body);
    if !signed_for(&headers, "bedrock") {
        return error(403, json!({"message": "The request signature we calculated does not match"}));
    }
    let input = body.pointer("/inputDataConfig/s3InputDataConfig/s3Uri").and_then(Value::as_str).unwrap_or_default();
    let Some(data) = state.files.lock().unwrap().get(input).cloned() else {
        return error(400, json!({"message": format!("cannot read {input}")}));
    };
    let job_id = format!("job{}", next());
    let arn = format!("arn:aws:bedrock:us-east-1:111122223333:model-invocation-job/{job_id}");
    let output = body.pointer("/outputDataConfig/s3OutputDataConfig/s3Uri").and_then(Value::as_str).unwrap_or_default();
    let name = input.rsplit('/').next().unwrap_or_default();
    let records: Vec<Value> = lines_of(&data)
        .into_iter()
        .map(|r| {
            let text = last_text(&r["modelInput"]);
            if text.contains("fail") {
                json!({"recordId": r["recordId"], "modelInput": r["modelInput"], "error": {"errorCode": 400, "errorMessage": "the mock was asked to fail"}})
            } else {
                json!({"recordId": r["recordId"], "modelInput": r["modelInput"], "modelOutput": anthropic_message(&text)})
            }
        })
        .collect();
    state.files.lock().unwrap().insert(format!("{output}{job_id}/{name}.out"), jsonl(&records));
    let job = json!({
        "jobArn": arn, "jobName": body["jobName"], "modelId": body["modelId"], "roleArn": body["roleArn"],
        "status": "Submitted", "inputDataConfig": body["inputDataConfig"], "outputDataConfig": body["outputDataConfig"],
    });
    state.batches.lock().unwrap().insert(arn.clone(), job);
    Json(json!({"jobArn": arn})).into_response()
}

async fn bedrock_get(State(state): St, Path(arn): Path<String>, headers: HeaderMap) -> Response {
    state.record("/cloud-batches/bedrock/get", &headers, &json!({"arn": arn}));
    if !signed_for(&headers, "bedrock") {
        return error(403, json!({"message": "The request signature we calculated does not match"}));
    }
    let mut jobs = state.batches.lock().unwrap();
    let Some(job) = jobs.get_mut(&arn) else { return error(404, json!({"message": "no such job"})) };
    job["status"] = json!(if job["status"] == "Stopping" { "Stopped" } else { "Completed" });
    Json(job.clone()).into_response()
}

async fn bedrock_stop(State(state): St, Path(arn): Path<String>, headers: HeaderMap) -> Response {
    state.record("/cloud-batches/bedrock/stop", &headers, &json!({"arn": arn}));
    if !signed_for(&headers, "bedrock") {
        return error(403, json!({"message": "The request signature we calculated does not match"}));
    }
    match state.batches.lock().unwrap().get_mut(&arn) {
        Some(job) => {
            job["status"] = json!("Stopping");
            Json(json!({})).into_response()
        }
        None => error(404, json!({"message": "no such job"})),
    }
}

// Vertex and Cloud Storage --------------------------------------------------------------------

async fn gcs_upload(
    State(state): St,
    Path(bucket): Path<String>,
    Query(q): Query<std::collections::HashMap<String, String>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    state.record("/cloud-batches/gcs/upload", &headers, &json!({"bucket": bucket, "query": q}));
    if !bearer_ok(&state, &headers) {
        return error(401, json!({"error": {"code": 401}}));
    }
    let name = q.get("name").cloned().unwrap_or_default();
    state.files.lock().unwrap().insert(format!("gs://{bucket}/{name}"), body.to_vec());
    Json(json!({"bucket": bucket, "name": name})).into_response()
}

async fn gcs_list(
    State(state): St,
    Path(bucket): Path<String>,
    Query(q): Query<std::collections::HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if !bearer_ok(&state, &headers) {
        return error(401, json!({"error": {"code": 401}}));
    }
    let start = format!("gs://{bucket}/{}", q.get("prefix").cloned().unwrap_or_default());
    let items: Vec<Value> = state
        .files
        .lock()
        .unwrap()
        .keys()
        .filter(|k| k.starts_with(&start))
        .map(|k| json!({"name": k.trim_start_matches(&format!("gs://{bucket}/"))}))
        .collect();
    Json(json!({"items": items})).into_response()
}

async fn gcs_get(State(state): St, Path((bucket, name)): Path<(String, String)>, headers: HeaderMap) -> Response {
    if !bearer_ok(&state, &headers) {
        return error(401, json!({"error": {"code": 401}}));
    }
    match state.files.lock().unwrap().get(&format!("gs://{bucket}/{name}")) {
        Some(data) => data.clone().into_response(),
        None => error(404, json!({"error": {"code": 404}})),
    }
}

async fn vertex_create(
    State(state): St,
    Path((project, location)): Path<(String, String)>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    state.record("/cloud-batches/vertex/create", &headers, &body);
    if !bearer_ok(&state, &headers) {
        return error(401, json!({"error": {"code": 401, "status": "UNAUTHENTICATED"}}));
    }
    let input = body.pointer("/inputConfig/gcsSource/uris/0").and_then(Value::as_str).unwrap_or_default();
    let Some(data) = state.files.lock().unwrap().get(input).cloned() else {
        return error(400, json!({"error": {"code": 400, "message": format!("cannot read {input}")}}));
    };
    let id = next();
    let prefix =
        body.pointer("/outputConfig/gcsDestination/outputUriPrefix").and_then(Value::as_str).unwrap_or_default();
    let dir = format!("{prefix}/prediction-model-{id}");
    let lines: Vec<Value> = lines_of(&data)
        .into_iter()
        .map(|l| {
            let text = last_text(&l["request"]);
            if text.contains("fail") {
                json!({"request": l["request"], "status": "INVALID_ARGUMENT: the mock was asked to fail"})
            } else {
                json!({"request": l["request"], "status": "", "response": {
                    "candidates": [{"content": {"role": "model", "parts": [{"text": format!("echo: {text}")}]}, "finishReason": "STOP"}],
                    "usageMetadata": {"promptTokenCount": 4, "candidatesTokenCount": 2, "totalTokenCount": 6},
                }})
            }
        })
        .collect();
    let failed = lines.iter().filter(|l| l["status"] != "").count();
    state.files.lock().unwrap().insert(format!("{dir}/predictions.jsonl"), jsonl(&lines));
    let name = format!("projects/{project}/locations/{location}/batchPredictionJobs/{id}");
    let job = json!({
        "name": name, "displayName": body["displayName"], "model": body["model"], "state": "JOB_STATE_PENDING",
        "outputInfo": {"gcsOutputDirectory": dir},
        "completionStats": {"successfulCount": (lines.len() - failed).to_string(), "failedCount": failed.to_string()},
    });
    state.batches.lock().unwrap().insert(name.clone(), job.clone());
    let mut answer = job;
    if let Some(o) = answer.as_object_mut() {
        o.remove("outputInfo");
        o.remove("completionStats");
    }
    Json(answer).into_response()
}

async fn vertex_get(
    State(state): St,
    Path((project, location, id)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> Response {
    if !bearer_ok(&state, &headers) {
        return error(401, json!({"error": {"code": 401, "status": "UNAUTHENTICATED"}}));
    }
    let name = format!("projects/{project}/locations/{location}/batchPredictionJobs/{id}");
    let mut jobs = state.batches.lock().unwrap();
    let Some(job) = jobs.get_mut(&name) else { return error(404, json!({"error": {"code": 404}})) };
    job["state"] =
        json!(if job["state"] == "JOB_STATE_CANCELLING" { "JOB_STATE_CANCELLED" } else { "JOB_STATE_SUCCEEDED" });
    Json(job.clone()).into_response()
}

async fn vertex_cancel(
    State(state): St,
    Path((project, location, id)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> Response {
    state.record("/cloud-batches/vertex/cancel", &headers, &json!({"id": id}));
    if !bearer_ok(&state, &headers) {
        return error(401, json!({"error": {"code": 401, "status": "UNAUTHENTICATED"}}));
    }
    let Some(id) = id.strip_suffix(":cancel") else { return error(404, json!({"error": {"code": 404}})) };
    let name = format!("projects/{project}/locations/{location}/batchPredictionJobs/{id}");
    match state.batches.lock().unwrap().get_mut(&name) {
        Some(job) => {
            job["state"] = json!("JOB_STATE_CANCELLING");
            Json(json!({})).into_response()
        }
        None => error(404, json!({"error": {"code": 404}})),
    }
}
