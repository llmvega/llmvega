//! Mock embedding and rerank APIs under `/retrieval/<provider>`: OpenAI-compatible rerank in
//! Cohere's shape (`/retrieval/cohere/rerank`) and Voyage's (`/retrieval/voyage/rerank`), Voyage
//! embeddings, Bedrock `InvokeModel` embeddings and the Bedrock Rerank API, and Google's Ranking
//! API. Each checks its provider's sign-in and refuses fields its provider does not take. A
//! document's relevance is the share of the query's words it contains. Every request is recorded
//! under its own path.

use std::sync::Arc;

use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use serde_json::{Value, json};

use super::MockState;

type St = State<Arc<MockState>>;

pub(crate) fn router() -> Router<Arc<MockState>> {
    Router::new()
        .route("/{style}/rerank", post(compat_rerank))
        .route("/voyage/embeddings", post(voyage_embeddings))
        .route("/bedrock/model/{model}/invoke", post(bedrock_invoke))
        .route("/bedrock/rerank", post(bedrock_rerank))
        .route("/vertex/v1/projects/{project}/locations/global/rankingConfigs/{config}", post(vertex_rank))
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
    headers.get(name).and_then(|v| v.to_str().ok()).unwrap_or_default()
}

fn error(status: u16, body: Value) -> Response {
    (StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST), Json(body)).into_response()
}

fn bearer_ok(state: &MockState, headers: &HeaderMap) -> bool {
    header_str(headers, "authorization") == format!("Bearer {}", state.api_key)
}

fn signed_for_bedrock(headers: &HeaderMap) -> bool {
    let auth = header_str(headers, "authorization");
    auth.starts_with("AWS4-HMAC-SHA256 ") && auth.contains("/bedrock/aws4_request")
}

fn relevance(query: &str, doc: &str) -> f64 {
    let words: Vec<String> = query.to_lowercase().split_whitespace().map(String::from).collect();
    let doc = doc.to_lowercase();
    words.iter().filter(|w| doc.contains(w.as_str())).count() as f64 / words.len().max(1) as f64
}

fn documents(body: &Value) -> Vec<String> {
    body["documents"].as_array().into_iter().flatten().filter_map(Value::as_str).map(String::from).collect()
}

fn words(texts: &[String]) -> u64 {
    texts.iter().map(|t| t.split_whitespace().count() as u64).sum()
}

async fn compat_rerank(
    State(state): St,
    Path(style): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    state.record(&format!("/retrieval/{style}/rerank"), &headers, &body);
    if !bearer_ok(&state, &headers) {
        return error(401, json!({"detail": "Provided API key is invalid."}));
    }
    let (wrong_field, list) = match style.as_str() {
        "voyage" => ("top_n", "data"),
        _ => ("top_k", "results"),
    };
    if body.get(wrong_field).is_some() {
        return error(400, json!({"detail": format!("Unexpected field `{wrong_field}`")}));
    }
    let docs = documents(&body);
    let query = body["query"].as_str().unwrap_or_default();
    // Every document is returned whatever was asked for, as some providers do.
    let results: Vec<Value> =
        docs.iter().enumerate().map(|(i, d)| json!({"index": i, "relevance_score": relevance(query, d)})).collect();
    let tokens = words(&docs) + words(&[query.to_string()]);
    json_ok(json!({"id": "rr-mock", list: results, "usage": {"total_tokens": tokens}}))
}

fn json_ok(v: Value) -> Response {
    Json(v).into_response()
}

async fn voyage_embeddings(State(state): St, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    state.record("/retrieval/voyage/embeddings", &headers, &body);
    if !bearer_ok(&state, &headers) {
        return error(401, json!({"detail": "Provided API key is invalid."}));
    }
    for field in ["dimensions", "user"] {
        if body.get(field).is_some() {
            return error(400, json!({"detail": format!("Unexpected field `{field}`")}));
        }
    }
    let dims = body["output_dimension"].as_u64().unwrap_or(4) as usize;
    let inputs: Vec<String> = match &body["input"] {
        Value::String(s) => vec![s.clone()],
        Value::Array(a) => a.iter().filter_map(Value::as_str).map(String::from).collect(),
        _ => vec![],
    };
    let data: Vec<Value> = inputs
        .iter()
        .enumerate()
        .map(|(i, t)| json!({"object": "embedding", "index": i, "embedding": vec![t.len() as f64; dims]}))
        .collect();
    json_ok(json!({"object": "list", "data": data, "model": body["model"], "usage": {"total_tokens": words(&inputs)}}))
}

async fn bedrock_invoke(
    State(state): St,
    Path(model): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    state.record("/retrieval/bedrock/invoke", &headers, &json!({"model": model, "body": body}));
    if !signed_for_bedrock(&headers) {
        return error(403, json!({"message": "The request signature we calculated does not match"}));
    }
    if model.contains("titan-embed") {
        let Some(text) = body["inputText"].as_str() else {
            return error(400, json!({"message": "inputText is required"}));
        };
        let dims = body["dimensions"].as_u64().unwrap_or(2) as usize;
        return json_ok(
            json!({"embedding": vec![text.len() as f64; dims], "inputTextTokenCount": text.split_whitespace().count()}),
        );
    }
    if model.contains("cohere.embed") {
        let texts: Vec<&str> = body["texts"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        if texts.is_empty() || texts.len() > 96 {
            return error(400, json!({"message": "texts must hold 1 to 96 items"}));
        }
        let vectors: Vec<Value> = texts.iter().map(|t| json!([t.len() as f64])).collect();
        return json_ok(
            json!({"id": "e", "texts": texts, "embeddings": {"float": vectors}, "response_type": "embeddings_by_type"}),
        );
    }
    if model.contains("nova") {
        let Some(text) = body.pointer("/singleEmbeddingParams/text/value").and_then(Value::as_str) else {
            return error(400, json!({"message": "singleEmbeddingParams.text.value is required"}));
        };
        return json_ok(json!({"embeddings": [{"embeddingType": "TEXT", "embedding": [text.len() as f64]}]}));
    }
    error(400, json!({"message": format!("The provided model identifier is invalid: {model}")}))
}

async fn bedrock_rerank(State(state): St, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    state.record("/retrieval/bedrock/rerank", &headers, &body);
    if !signed_for_bedrock(&headers) {
        return error(403, json!({"message": "The request signature we calculated does not match"}));
    }
    let query = body.pointer("/queries/0/textQuery/text").and_then(Value::as_str).unwrap_or_default();
    let count = body
        .pointer("/rerankingConfiguration/bedrockRerankingConfiguration/numberOfResults")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let mut results: Vec<(usize, f64)> = body["sources"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .map(|(i, s)| {
            let doc = s.pointer("/inlineDocumentSource/textDocument/text").and_then(Value::as_str).unwrap_or_default();
            (i, relevance(query, doc))
        })
        .collect();
    results.sort_by(|a, b| b.1.total_cmp(&a.1));
    results.truncate(count);
    let results: Vec<Value> = results.iter().map(|(i, s)| json!({"index": i, "relevanceScore": s})).collect();
    json_ok(json!({"results": results}))
}

async fn vertex_rank(
    State(state): St,
    Path((project, config)): Path<(String, String)>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    state.record("/retrieval/vertex/rank", &headers, &json!({"project": project, "config": config, "body": body}));
    if !bearer_ok(&state, &headers) {
        return error(401, json!({"error": {"code": 401, "status": "UNAUTHENTICATED"}}));
    }
    if config != "default_ranking_config:rank" || header_str(&headers, "x-goog-user-project") != project {
        return error(400, json!({"error": {"code": 400, "status": "INVALID_ARGUMENT"}}));
    }
    let query = body["query"].as_str().unwrap_or_default();
    let mut records: Vec<(String, f64)> = body["records"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| {
            (
                r["id"].as_str().unwrap_or_default().to_string(),
                relevance(query, r["content"].as_str().unwrap_or_default()),
            )
        })
        .filter(|(_, s)| *s > 0.0)
        .collect();
    records.sort_by(|a, b| b.1.total_cmp(&a.1));
    if let Some(n) = body["topN"].as_u64() {
        records.truncate(n as usize);
    }
    let records: Vec<Value> = records.iter().map(|(id, s)| json!({"id": id, "score": s})).collect();
    json_ok(json!({"records": records}))
}
