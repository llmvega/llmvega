//! Search services and an OCR model, each in its own API's shape.
//!
//! Search services live under `/search/<provider>`, at the paths their APIs use: `perplexity`,
//! `tavily`, `exa` and `serper` take a POST to `/search`; `brave` a GET to `/res/v1/web/search`;
//! `google_pse` a GET to `/customsearch/v1`; `searxng` a GET to `/search`. Each answers up to three
//! results about the query, wants the mock's key where the service has one, and fails with 500 for
//! a query containing `fail` and with 401 (repeating the key it was sent) for one containing
//! `unauthorized`.
//!
//! `/v1/ocr` reads a `data:` URL document as text, each form feed starting a new page.

use std::{collections::HashMap, sync::Arc};

use axum::{
    Json,
    extract::{Path, Query, State},
    http::HeaderMap,
    response::{IntoResponse, Response},
};
use base64::Engine as _;
use serde_json::{Value, json};

use crate::{
    MockState,
    cloud::{json_error, openai_gate},
};

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

/// The key a provider was sent, where its API puts it.
fn key_sent(provider: &str, headers: &HeaderMap, query: &HashMap<String, String>) -> Option<String> {
    let bearer = || header(headers, "authorization").and_then(|v| v.strip_prefix("Bearer ")).map(String::from);
    match provider {
        "perplexity" | "tavily" => bearer(),
        "exa" | "serper" => header(headers, "x-api-key").map(String::from),
        "brave" => header(headers, "x-subscription-token").map(String::from),
        "google_pse" => query.get("key").cloned(),
        _ => None,
    }
}

fn results(q: &str, n: usize) -> Vec<(String, String, String)> {
    (1..=n.min(3))
        .map(|i| {
            (
                format!("Result {i} for {q}"),
                format!("https://example.com/{i}"),
                format!("What page {i} says about {q}."),
            )
        })
        .collect()
}

async fn answer(
    state: &MockState,
    provider: &str,
    headers: &HeaderMap,
    query: HashMap<String, String>,
    body: Value,
) -> Response {
    let mut seen = body.clone();
    if let Value::Object(o) = &mut seen {
        o.insert("_query".into(), json!(query));
    }
    state.record(&format!("/search/{provider}"), headers, &seen);
    let sent = key_sent(provider, headers, &query);
    let q = body
        .get("query")
        .or_else(|| body.get("q"))
        .and_then(Value::as_str)
        .map(String::from)
        .or_else(|| query.get("q").cloned())
        .unwrap_or_default();
    if provider != "searxng" && sent.as_deref() != Some(state.api_key.as_str()) || q.contains("unauthorized") {
        return json_error(401, json!({"error": format!("invalid key {}", sent.unwrap_or_default())}));
    }
    if q.contains("fail") {
        return json_error(500, json!({"error": "the index is down"}));
    }
    let count = |v: Option<&Value>| v.and_then(Value::as_u64).map(|n| n as usize);
    let n = count(body.get("max_results"))
        .or_else(|| count(body.get("numResults")))
        .or_else(|| count(body.get("num")))
        .or_else(|| query.get("count").or_else(|| query.get("num")).and_then(|c| c.parse().ok()))
        .unwrap_or(10);
    let found = results(&q, n);
    let doc = match provider {
        "perplexity" => {
            json!({"results": found.iter().map(|(t, u, s)| json!({"title": t, "url": u, "snippet": s, "date": "2026-11-01"})).collect::<Vec<_>>()})
        }
        "tavily" => {
            json!({"query": q, "results": found.iter().map(|(t, u, s)| json!({"title": t, "url": u, "content": s, "score": 0.9})).collect::<Vec<_>>()})
        }
        "exa" => {
            json!({"results": found.iter().map(|(t, u, s)| json!({"title": t, "url": u, "text": s, "publishedDate": "2026-11-02"})).collect::<Vec<_>>()})
        }
        "brave" => {
            json!({"web": {"results": found.iter().map(|(t, u, s)| json!({"title": t, "url": u, "description": format!("<strong>{s}</strong>")})).collect::<Vec<_>>()}})
        }
        "google_pse" => {
            json!({"items": found.iter().map(|(t, u, s)| json!({"title": t, "link": u, "snippet": s})).collect::<Vec<_>>()})
        }
        "serper" => {
            json!({"organic": found.iter().map(|(t, u, s)| json!({"title": t, "link": u, "snippet": s})).collect::<Vec<_>>()})
        }
        _ => {
            json!({"results": found.iter().map(|(t, u, s)| json!({"title": t, "url": u, "content": s})).collect::<Vec<_>>()})
        }
    };
    Json(doc).into_response()
}

pub(crate) async fn search_post(
    State(state): State<Arc<MockState>>,
    Path(provider): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    answer(&state, &provider, &headers, HashMap::new(), body).await
}

pub(crate) async fn search_get(
    State(state): State<Arc<MockState>>,
    Path(provider): Path<String>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    answer(&state, &provider, &headers, query, json!({})).await
}

pub(crate) async fn brave(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    answer(&state, "brave", &headers, query, json!({})).await
}

pub(crate) async fn google(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    answer(&state, "google_pse", &headers, query, json!({})).await
}

/// Mistral's OCR API: the document's text, page by page.
pub(crate) async fn ocr(State(state): State<Arc<MockState>>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    // What is recorded leaves out the document itself, which may be large.
    let mut seen = body.clone();
    seen["document"] = json!({"type": body.pointer("/document/type")});
    let model = match openai_gate(&state, "/v1/ocr", &headers, &seen) {
        Ok(m) => m,
        Err(r) => return *r,
    };
    let url = body
        .pointer("/document/document_url")
        .or_else(|| body.pointer("/document/image_url"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let Some((_, data)) = url.split_once(";base64,") else {
        return json_error(400, json!({"message": "the mock reads only data: URLs"}));
    };
    let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(data) else {
        return json_error(400, json!({"message": "invalid base64"}));
    };
    let text = String::from_utf8_lossy(&bytes);
    let pages: Vec<Value> = text
        .split('\u{c}')
        .enumerate()
        .map(|(i, page)| json!({"index": i, "markdown": page.trim(), "images": [], "dimensions": {"dpi": 200, "height": 2200, "width": 1700}}))
        .collect();
    let n = pages.len();
    Json(json!({
        "pages": pages,
        "model": model,
        "document_annotation": null,
        "usage_info": {"pages_processed": n, "doc_size_bytes": bytes.len()},
    }))
    .into_response()
}
