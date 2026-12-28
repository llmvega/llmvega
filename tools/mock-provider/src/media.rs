//! Mock image and audio APIs, each under `/media/<provider>` so none shares a path with the OpenAI
//! mock: Deepgram, ElevenLabs, AssemblyAI, Soniox, Amazon Polly, Stability AI, Black Forest Labs,
//! fal.ai, Runway, and the Gemini API's, Vertex AI's and Bedrock's image and speech models. Each
//! checks the provider's own sign-in. Jobs report themselves unfinished on their first read, so
//! polling is exercised. Every request is recorded under `/media/<provider>/…`.
//!
//! Directives: a prompt or input containing `forbidden` is refused as the provider refuses content.

use std::sync::Arc;

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Multipart, Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base64::Engine;
use serde_json::{Value, json};

use super::MockState;

type St = State<Arc<MockState>>;
type Q = Query<std::collections::HashMap<String, String>>;

fn b64(data: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(data)
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
    headers.get(name).and_then(|v| v.to_str().ok()).unwrap_or_default()
}

fn host(headers: &HeaderMap) -> String {
    format!("http://{}", header_str(headers, "host"))
}

fn error(status: u16, body: Value) -> Response {
    (StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST), Json(body)).into_response()
}

fn audio(ct: &str, data: Vec<u8>) -> Response {
    ([(header::CONTENT_TYPE, ct.to_string())], data).into_response()
}

/// The text fields and file sizes of a form, as JSON.
async fn read_form(mut form: Multipart) -> Value {
    let mut out = serde_json::Map::new();
    while let Ok(Some(field)) = form.next_field().await {
        let name = field.name().unwrap_or_default().to_string();
        let file = field.file_name().map(String::from);
        let data = field.bytes().await.unwrap_or_default();
        out.insert(
            name,
            match file {
                Some(f) => json!({"filename": f, "bytes": data.len()}),
                None => json!(String::from_utf8_lossy(&data)),
            },
        );
    }
    Value::Object(out)
}

/// How many times a job has been read before; the first read finds it unfinished.
fn reads(state: &MockState, id: &str) -> u32 {
    let mut polls = state.media_polls.lock().unwrap();
    let n = polls.entry(id.to_string()).or_default();
    *n += 1;
    *n - 1
}

const TRANSCRIPT: &str = "Hello from the mock. Goodbye.";

pub(crate) fn router() -> Router<Arc<MockState>> {
    Router::new()
        .route("/deepgram/v1/listen", post(deepgram_listen))
        .route("/deepgram/v1/speak", post(deepgram_speak))
        .route("/elevenlabs/v1/text-to-speech/{voice}", post(elevenlabs_speak))
        .route("/elevenlabs/v1/speech-to-text", post(elevenlabs_listen))
        .route("/assemblyai/v2/upload", post(assemblyai_upload))
        .route("/assemblyai/v2/transcript", post(assemblyai_start))
        .route("/assemblyai/v2/transcript/{id}", get(assemblyai_get))
        .route("/assemblyai/v2/transcript/{id}/{part}", get(assemblyai_part))
        .route("/soniox/v1/files", post(soniox_upload))
        .route("/soniox/v1/files/{id}", axum::routing::delete(soniox_delete))
        .route("/soniox/v1/transcriptions", post(soniox_start))
        .route("/soniox/v1/transcriptions/{id}", get(soniox_get).delete(soniox_delete))
        .route("/soniox/v1/transcriptions/{id}/transcript", get(soniox_transcript))
        .route("/polly/v1/speech", post(polly_speak))
        .route("/stability/v2beta/stable-image/generate/{kind}", post(stability))
        .route("/bfl/v1/get_result", get(bfl_result))
        .route("/bfl/v1/{model}", post(bfl_start))
        .route("/fal/{*model}", post(fal))
        .route("/runway/v1/text_to_image", post(runway_start))
        .route("/runway/v1/tasks/{id}", get(runway_task))
        .route("/files/{name}", get(file))
        .route("/gemini/v1beta/models/{model_action}", post(gemini))
        .route(
            "/vertex/v1/projects/{project}/locations/{location}/publishers/google/models/{model_action}",
            post(vertex),
        )
        .route("/bedrock/model/{model}/invoke", post(bedrock))
}

// --- Deepgram

fn token_ok(state: &MockState, headers: &HeaderMap) -> bool {
    header_str(headers, "authorization") == format!("Token {}", state.api_key)
}

async fn deepgram_listen(State(state): St, Query(q): Q, headers: HeaderMap, body: Bytes) -> Response {
    if !token_ok(&state, &headers) {
        return error(401, json!({"err_code": "INVALID_AUTH", "err_msg": "Invalid credentials."}));
    }
    state.record(
        "/media/deepgram/v1/listen",
        &headers,
        &json!({"query": q, "bytes": body.len(), "content_type": header_str(&headers, "content-type")}),
    );
    let words = json!([
        {"word": "hello", "punctuated_word": "Hello", "start": 0.0, "end": 0.4},
        {"word": "from", "punctuated_word": "from", "start": 0.5, "end": 0.7},
        {"word": "the", "punctuated_word": "the", "start": 0.7, "end": 0.8},
        {"word": "mock", "punctuated_word": "mock.", "start": 0.8, "end": 1.2},
        {"word": "goodbye", "punctuated_word": "Goodbye.", "start": 2.0, "end": 2.5}
    ]);
    let mut v = json!({
        "metadata": {"duration": 3.25, "channels": 1},
        "results": {"channels": [{"detected_language": "en", "alternatives": [{"transcript": TRANSCRIPT, "words": words}]}]}
    });
    if q.get("utterances").map(String::as_str) == Some("true") {
        v["results"]["utterances"] = json!([
            {"start": 0.0, "end": 1.2, "transcript": "Hello from the mock."},
            {"start": 2.0, "end": 2.5, "transcript": "Goodbye."}
        ]);
    }
    Json(v).into_response()
}

async fn deepgram_speak(State(state): St, Query(q): Q, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if !token_ok(&state, &headers) {
        return error(401, json!({"err_code": "INVALID_AUTH", "err_msg": "Invalid credentials."}));
    }
    state.record("/media/deepgram/v1/speak", &headers, &json!({"query": q, "body": body}));
    let encoding = q.get("encoding").cloned().unwrap_or_default();
    audio("audio/mpeg", format!("deepgram:{encoding}:{}", body["text"].as_str().unwrap_or_default()).into_bytes())
}

// --- ElevenLabs

fn xi_ok(state: &MockState, headers: &HeaderMap) -> bool {
    header_str(headers, "xi-api-key") == state.api_key
}

async fn elevenlabs_speak(
    State(state): St,
    Path(voice): Path<String>,
    Query(q): Q,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !xi_ok(&state, &headers) {
        return error(401, json!({"detail": {"status": "invalid_api_key", "message": "Invalid API key"}}));
    }
    state.record("/media/elevenlabs/v1/text-to-speech", &headers, &json!({"voice": voice, "query": q, "body": body}));
    let format = q.get("output_format").cloned().unwrap_or_default();
    if format.starts_with("pcm") {
        return audio("audio/pcm", vec![1, 0, 2, 0]);
    }
    audio("audio/mpeg", format!("elevenlabs:{format}:{voice}").into_bytes())
}

async fn elevenlabs_listen(State(state): St, headers: HeaderMap, form: Multipart) -> Response {
    if !xi_ok(&state, &headers) {
        return error(401, json!({"detail": {"status": "invalid_api_key", "message": "Invalid API key"}}));
    }
    let form = read_form(form).await;
    state.record("/media/elevenlabs/v1/speech-to-text", &headers, &form);
    Json(json!({
        "language_code": "eng",
        "text": TRANSCRIPT,
        "words": [
            {"text": "Hello", "start": 0.0, "end": 0.4, "type": "word"},
            {"text": " ", "start": 0.4, "end": 0.5, "type": "spacing"},
            {"text": "mock.", "start": 0.5, "end": 1.0, "type": "word"},
            {"text": "(laughs)", "start": 1.0, "end": 1.5, "type": "audio_event"},
            {"text": "Goodbye.", "start": 2.0, "end": 2.75, "type": "word"}
        ]
    }))
    .into_response()
}

// --- AssemblyAI

fn plain_key_ok(state: &MockState, headers: &HeaderMap) -> bool {
    header_str(headers, "authorization") == state.api_key
}

async fn assemblyai_upload(State(state): St, headers: HeaderMap, body: Bytes) -> Response {
    if !plain_key_ok(&state, &headers) {
        return error(401, json!({"error": "Authentication error, API token missing/invalid"}));
    }
    state.record("/media/assemblyai/v2/upload", &headers, &json!({"bytes": body.len()}));
    Json(json!({"upload_url": "https://cdn.assemblyai.mock/upload/1"})).into_response()
}

async fn assemblyai_start(State(state): St, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if !plain_key_ok(&state, &headers) {
        return error(401, json!({"error": "Authentication error, API token missing/invalid"}));
    }
    state.record("/media/assemblyai/v2/transcript", &headers, &body);
    Json(json!({"id": "aai-1", "status": "queued"})).into_response()
}

async fn assemblyai_get(State(state): St, Path(id): Path<String>, headers: HeaderMap) -> Response {
    if !plain_key_ok(&state, &headers) {
        return error(401, json!({"error": "Authentication error, API token missing/invalid"}));
    }
    if reads(&state, &format!("aai-{id}")) == 0 {
        return Json(json!({"id": id, "status": "processing"})).into_response();
    }
    Json(json!({
        "id": id, "status": "completed", "text": TRANSCRIPT, "language_code": "en", "audio_duration": 4,
        "words": [{"text": "Hello", "start": 0, "end": 400}, {"text": "Goodbye.", "start": 2000, "end": 2500}]
    }))
    .into_response()
}

async fn assemblyai_part(State(state): St, Path((id, part)): Path<(String, String)>, headers: HeaderMap) -> Response {
    if !plain_key_ok(&state, &headers) {
        return error(401, json!({"error": "Authentication error, API token missing/invalid"}));
    }
    state.record(&format!("/media/assemblyai/v2/transcript/{part}"), &headers, &json!({"id": id}));
    match part.as_str() {
        "sentences" => Json(json!({"sentences": [
            {"text": "Hello from the mock.", "start": 0, "end": 1200},
            {"text": "Goodbye.", "start": 2000, "end": 2500}
        ]}))
        .into_response(),
        "srt" => "1\n00:00:00,000 --> 00:00:02,500\nHello from the mock. Goodbye.\n".into_response(),
        _ => error(404, json!({"error": "not found"})),
    }
}

// --- Soniox

fn bearer_ok(state: &MockState, headers: &HeaderMap) -> bool {
    header_str(headers, "authorization") == format!("Bearer {}", state.api_key)
}

async fn soniox_upload(State(state): St, headers: HeaderMap, form: Multipart) -> Response {
    if !bearer_ok(&state, &headers) {
        return error(401, json!({"error_type": "unauthenticated", "message": "Invalid API key."}));
    }
    let form = read_form(form).await;
    state.record("/media/soniox/v1/files", &headers, &form);
    Json(json!({"id": "file-1", "filename": form["file"]["filename"]})).into_response()
}

async fn soniox_start(State(state): St, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if !bearer_ok(&state, &headers) {
        return error(401, json!({"error_type": "unauthenticated", "message": "Invalid API key."}));
    }
    state.record("/media/soniox/v1/transcriptions", &headers, &body);
    Json(json!({"id": "tr-1", "status": "queued"})).into_response()
}

async fn soniox_get(State(state): St, Path(id): Path<String>, headers: HeaderMap) -> Response {
    if !bearer_ok(&state, &headers) {
        return error(401, json!({"error_type": "unauthenticated", "message": "Invalid API key."}));
    }
    if reads(&state, &format!("soniox-{id}")) == 0 {
        return Json(json!({"id": id, "status": "processing"})).into_response();
    }
    Json(json!({"id": id, "status": "completed", "audio_duration_ms": 5500})).into_response()
}

async fn soniox_transcript(State(state): St, Path(id): Path<String>, headers: HeaderMap) -> Response {
    if !bearer_ok(&state, &headers) {
        return error(401, json!({"error_type": "unauthenticated", "message": "Invalid API key."}));
    }
    Json(json!({"id": id, "text": "Hello there.", "tokens": [
        {"text": "Hel", "start_ms": 0, "end_ms": 200},
        {"text": "lo", "start_ms": 200, "end_ms": 400},
        {"text": " there.", "start_ms": 500, "end_ms": 900}
    ]}))
    .into_response()
}

async fn soniox_delete(State(state): St, Path(id): Path<String>, headers: HeaderMap) -> Response {
    if !bearer_ok(&state, &headers) {
        return error(401, json!({"error_type": "unauthenticated", "message": "Invalid API key."}));
    }
    state.record("/media/soniox/delete", &headers, &json!({"id": id}));
    StatusCode::NO_CONTENT.into_response()
}

// --- Polly

fn signed_for(headers: &HeaderMap, service: &str) -> bool {
    let auth = header_str(headers, "authorization");
    auth.starts_with("AWS4-HMAC-SHA256 ") && auth.contains(&format!("/{service}/aws4_request"))
}

async fn polly_speak(State(state): St, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if !signed_for(&headers, "polly") {
        return error(403, json!({"message": "The request signature we calculated does not match"}));
    }
    state.record("/media/polly/v1/speech", &headers, &body);
    if body["OutputFormat"] == "pcm" {
        return audio("audio/pcm", vec![1, 0, 2, 0, 3, 0]);
    }
    audio(
        "audio/mpeg",
        format!(
            "polly:{}:{}",
            body["VoiceId"].as_str().unwrap_or_default(),
            body["Engine"].as_str().unwrap_or_default()
        )
        .into_bytes(),
    )
}

// --- Stability

async fn stability(State(state): St, Path(kind): Path<String>, headers: HeaderMap, form: Multipart) -> Response {
    if !bearer_ok(&state, &headers) {
        return error(401, json!({"name": "unauthorized", "errors": ["authorization: invalid or missing"]}));
    }
    if header_str(&headers, "accept") != "application/json" {
        return error(400, json!({"name": "bad_request", "errors": ["accept: must be application/json"]}));
    }
    let form = read_form(form).await;
    let n = state.record(&format!("/media/stability/{kind}"), &headers, &form);
    if form["prompt"].as_str().unwrap_or_default().contains("forbidden") {
        return Json(json!({"image": "", "finish_reason": "CONTENT_FILTERED", "seed": 1})).into_response();
    }
    Json(json!({"image": b64(format!("stability-{kind}-{n}").as_bytes()), "finish_reason": "SUCCESS", "seed": 7}))
        .into_response()
}

// --- Black Forest Labs

async fn bfl_start(
    State(state): St,
    Path(model): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if header_str(&headers, "x-key") != state.api_key {
        return error(403, json!({"detail": "Not authenticated - Invalid Authentication"}));
    }
    let n = state.record(&format!("/media/bfl/{model}"), &headers, &body);
    let id = format!("bfl-{n}");
    let refused = body["prompt"].as_str().unwrap_or_default().contains("forbidden");
    state.media_polls.lock().unwrap().insert(format!("{id}-refused"), u32::from(refused));
    Json(json!({"id": id, "polling_url": format!("{}/media/bfl/v1/get_result?id={id}", host(&headers))}))
        .into_response()
}

async fn bfl_result(State(state): St, Query(q): Q, headers: HeaderMap) -> Response {
    if header_str(&headers, "x-key") != state.api_key {
        return error(403, json!({"detail": "Not authenticated - Invalid Authentication"}));
    }
    let id = q.get("id").cloned().unwrap_or_default();
    if reads(&state, &id) == 0 {
        return Json(json!({"id": id, "status": "Pending"})).into_response();
    }
    if state.media_polls.lock().unwrap().get(&format!("{id}-refused")) == Some(&1) {
        return Json(json!({"id": id, "status": "Content Moderated"})).into_response();
    }
    Json(json!({"id": id, "status": "Ready", "result": {"sample": format!("{}/media/files/{id}.png", host(&headers))}}))
        .into_response()
}

/// A finished image, served to anyone (as the providers' delivery addresses are); asking with
/// credentials is refused, so a test sees they are not sent.
async fn file(State(state): St, Path(name): Path<String>, headers: HeaderMap) -> Response {
    if headers.contains_key("authorization") || headers.contains_key("x-key") {
        return error(400, json!({"error": "credentials were sent to the delivery address"}));
    }
    state.record("/media/files", &headers, &json!({"name": name}));
    ([(header::CONTENT_TYPE, "image/png")], format!("PNG:{name}").into_bytes()).into_response()
}

// --- fal.ai

async fn fal(State(state): St, Path(model): Path<String>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if header_str(&headers, "authorization") != format!("Key {}", state.api_key) {
        return error(401, json!({"detail": "Invalid key"}));
    }
    state.record(&format!("/media/fal/{model}"), &headers, &body);
    let n = body["num_images"].as_u64().unwrap_or(1);
    let sync = body["sync_mode"].as_bool() == Some(true);
    let images: Vec<Value> = (0..n)
        .map(|i| {
            let url = if sync {
                format!("data:image/png;base64,{}", b64(format!("fal-{i}").as_bytes()))
            } else {
                format!("{}/media/files/fal-{i}.png", host(&headers))
            };
            json!({"url": url, "width": 1024, "height": 1024, "content_type": "image/png"})
        })
        .collect();
    Json(json!({"images": images, "seed": 1, "has_nsfw_concepts": [false]})).into_response()
}

// --- Runway

async fn runway_start(State(state): St, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if !bearer_ok(&state, &headers) {
        return error(401, json!({"error": "Invalid API key"}));
    }
    if header_str(&headers, "x-runway-version").is_empty() {
        return error(400, json!({"error": "X-Runway-Version header is required"}));
    }
    let n = state.record("/media/runway/text_to_image", &headers, &body);
    Json(json!({"id": format!("task-{n}")})).into_response()
}

async fn runway_task(State(state): St, Path(id): Path<String>, headers: HeaderMap) -> Response {
    if !bearer_ok(&state, &headers) {
        return error(401, json!({"error": "Invalid API key"}));
    }
    if reads(&state, &id) == 0 {
        return Json(json!({"id": id, "status": "RUNNING"})).into_response();
    }
    Json(json!({"id": id, "status": "SUCCEEDED", "output": [format!("{}/media/files/{id}.png", host(&headers))]}))
        .into_response()
}

// --- Google

fn google_answer(model: &str, action: &str, body: &Value, n: u32) -> Response {
    let prompt = body.pointer("/instances/0/prompt").or_else(|| body.pointer("/contents/0/parts/0/text"));
    if prompt.and_then(Value::as_str).unwrap_or_default().contains("forbidden") {
        return Json(json!({"promptFeedback": {"blockReason": "SAFETY"}})).into_response();
    }
    match action {
        "predict" => {
            let count = body.pointer("/parameters/sampleCount").and_then(Value::as_u64).unwrap_or(1);
            let preds: Vec<Value> = (0..count)
                .map(|i| json!({"bytesBase64Encoded": b64(format!("imagen-{i}").as_bytes()), "mimeType": "image/png"}))
                .collect();
            Json(json!({"predictions": preds})).into_response()
        }
        "generateContent" if model.contains("tts") => {
            let voice = body
                .pointer("/generationConfig/speechConfig/voiceConfig/prebuiltVoiceConfig/voiceName")
                .and_then(Value::as_str)
                .unwrap_or_default();
            Json(json!({"candidates": [{"content": {"role": "model", "parts": [{"inlineData": {
                "mimeType": "audio/L16;codec=pcm;rate=24000", "data": b64(format!("pcm-{voice}").as_bytes())}}]}}]}))
            .into_response()
        }
        "generateContent" => Json(json!({"candidates": [{"content": {"role": "model", "parts": [
            {"text": "Here is your image."},
            {"inlineData": {"mimeType": "image/png", "data": b64(format!("gemini-image-{n}").as_bytes())}}
        ]}, "finishReason": "STOP"}]}))
        .into_response(),
        _ => error(404, json!({"error": {"code": 404, "message": "unknown action", "status": "NOT_FOUND"}})),
    }
}

async fn gemini(
    State(state): St,
    Path(model_action): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if header_str(&headers, "x-goog-api-key") != state.api_key {
        return error(
            400,
            json!({"error": {"code": 400, "message": "API key not valid.", "status": "INVALID_ARGUMENT"}}),
        );
    }
    let (model, action) = model_action.split_once(':').unwrap_or((&model_action, ""));
    let n = state.record(&format!("/media/gemini/{action}"), &headers, &json!({"model_name": model, "body": body}));
    google_answer(model, action, &body, n)
}

async fn vertex(
    State(state): St,
    Path((_, _, model_action)): Path<(String, String, String)>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !bearer_ok(&state, &headers) {
        return error(
            401,
            json!({"error": {"code": 401, "message": "Request had invalid authentication credentials.", "status": "UNAUTHENTICATED"}}),
        );
    }
    let (model, action) = model_action.split_once(':').unwrap_or((&model_action, ""));
    let n = state.record(&format!("/media/vertex/{action}"), &headers, &json!({"model_name": model, "body": body}));
    google_answer(model, action, &body, n)
}

// --- Bedrock

async fn bedrock(State(state): St, Path(model): Path<String>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if !signed_for(&headers, "bedrock") {
        return error(403, json!({"message": "The request signature we calculated does not match"}));
    }
    let n = state.record("/media/bedrock/invoke", &headers, &json!({"model_name": model, "body": body}));
    if model.contains("stability.") {
        if body["prompt"].as_str().unwrap_or_default().contains("forbidden") {
            return Json(json!({"seeds": [1], "finish_reasons": ["Filter reason: prompt"], "images": []}))
                .into_response();
        }
        return Json(json!({"seeds": [1], "finish_reasons": [null], "images": [b64(format!("sd-{n}").as_bytes())]}))
            .into_response();
    }
    let count = body.pointer("/imageGenerationConfig/numberOfImages").and_then(Value::as_u64).unwrap_or(1);
    let images: Vec<String> = (0..count).map(|i| b64(format!("canvas-{i}").as_bytes())).collect();
    Json(json!({"images": images})).into_response()
}
