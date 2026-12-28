//! `Idempotency-Key` on management POSTs (ARCHITECTURE.md §6a).
//!
//! A retry with the same key gets the first response back instead of repeating the change. That
//! response can hold a new key's secret, which must survive for the retry yet must not sit in the
//! database readable, so it is encrypted with a key derived from the pepper and the client's
//! idempotency key. The database holds neither: it stores only a hash of the client's key. Only
//! successes are kept: a failed request changed nothing, so its key is released for another try.

use std::sync::Arc;

use axum::{
    body::{Body, to_bytes},
    extract::{Request, State},
    http::{HeaderValue, Method, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use chacha20poly1305::{
    ChaCha20Poly1305, KeyInit, Nonce,
    aead::{Aead, AeadCore, OsRng},
};
use lv_store::{IdempotencyClaim, keys};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::Problem;
use crate::{AppState, AuthContext};

const MAX_BODY: usize = 4 * 1024 * 1024;
const NONCE_LEN: usize = 12;

#[derive(Serialize, Deserialize)]
struct Stored {
    content_type: Option<String>,
    etag: Option<String>,
    body: String,
}

fn cipher(pepper: &[u8], caller: &str, client_key: &str) -> Option<ChaCha20Poly1305> {
    ChaCha20Poly1305::new_from_slice(&keys::hash(pepper, &format!("idempotency-encrypt:{caller}:{client_key}"))).ok()
}

fn seal(cipher: &ChaCha20Poly1305, stored: &Stored) -> Option<Vec<u8>> {
    let nonce = ChaCha20Poly1305::generate_nonce(&mut OsRng);
    let sealed = cipher.encrypt(&nonce, serde_json::to_vec(stored).ok()?.as_slice()).ok()?;
    Some([nonce.as_slice(), &sealed].concat())
}

fn open(cipher: &ChaCha20Poly1305, data: &[u8]) -> Option<Stored> {
    if data.len() < NONCE_LEN {
        return None;
    }
    let (nonce, sealed) = data.split_at(NONCE_LEN);
    serde_json::from_slice(&cipher.decrypt(Nonce::from_slice(nonce), sealed).ok()?).ok()
}

fn replay(status: u16, stored: Stored) -> Response {
    let mut resp = Response::new(Body::from(stored.body));
    *resp.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::OK);
    let headers = resp.headers_mut();
    if let Some(v) = stored.content_type.and_then(|v| v.parse().ok()) {
        headers.insert(header::CONTENT_TYPE, v);
    }
    if let Some(v) = stored.etag.and_then(|v| v.parse().ok()) {
        headers.insert(header::ETAG, v);
    }
    headers.insert("idempotency-replayed", HeaderValue::from_static("true"));
    resp
}

pub(crate) async fn layer(State(state): State<Arc<AppState>>, req: Request, next: Next) -> Response {
    let client_key = req.headers().get("idempotency-key").map(|v| v.to_str().map(str::to_owned));
    let (Method::POST, Some(client_key), Some(store), Some(pepper)) =
        (req.method().clone(), client_key, state.store.clone(), state.key_pepper.clone())
    else {
        return next.run(req).await;
    };
    let client_key = match client_key {
        Ok(k) if (1..=255).contains(&k.len()) => k,
        _ => return Problem::invalid("`Idempotency-Key` must be 1 to 255 visible characters").into_response(),
    };
    // Keys belong to whoever is calling: a key, else a signed-in user, else the master key.
    let auth = req.extensions().get::<Arc<AuthContext>>();
    let caller = match auth.and_then(|a| a.key_id.or(a.user_id)) {
        Some(id) => id.to_string(),
        None => "master".to_string(),
    };
    let (parts, body) = req.into_parts();
    let Ok(body) = to_bytes(body, MAX_BODY).await else {
        return Problem::new(StatusCode::PAYLOAD_TOO_LARGE, "too_large", "the request body is too large")
            .into_response();
    };
    let mut hasher = Sha256::new();
    hasher.update(parts.method.as_str());
    hasher.update([0]);
    hasher.update(parts.uri.to_string());
    hasher.update([0]);
    hasher.update(&body);
    let fingerprint = hasher.finalize().to_vec();
    let key_hash = keys::hash(&pepper, &format!("idempotency:{caller}:{client_key}"));
    let Some(cipher) = cipher(&pepper, &caller, &client_key) else {
        return Problem::new(StatusCode::INTERNAL_SERVER_ERROR, "error", "cannot set up encryption").into_response();
    };

    match store.claim_idempotency(&key_hash, &fingerprint).await {
        Ok(IdempotencyClaim::Claimed) => {}
        Ok(IdempotencyClaim::InProgress) => {
            let mut resp = Problem::new(
                StatusCode::CONFLICT,
                "idempotency_in_progress",
                "a request with this key is still running",
            )
            .into_response();
            resp.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
            return resp;
        }
        Ok(IdempotencyClaim::Mismatch) => {
            return Problem::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "idempotency_key_reused",
                "this `Idempotency-Key` was already used for a different request",
            )
            .into_response();
        }
        Ok(IdempotencyClaim::Done { status, response }) => {
            return match open(&cipher, &response) {
                Some(stored) => replay(status, stored),
                None => Problem::new(StatusCode::INTERNAL_SERVER_ERROR, "error", "the stored response cannot be read")
                    .into_response(),
            };
        }
        Err(e) => return Problem::from(e).into_response(),
    }

    // Detached from the connection: if the client hangs up mid-request, which is exactly when it
    // will retry, the work still finishes and its response is there for the retry.
    let request = Request::from_parts(parts, Body::from(body));
    let task = tokio::spawn(async move {
        let response = next.run(request).await;
        let (parts, body) = response.into_parts();
        let body = to_bytes(body, MAX_BODY).await.unwrap_or_default();
        let outcome = if parts.status.is_success() {
            let header = |name| parts.headers.get(name).and_then(|v: &HeaderValue| v.to_str().ok()).map(String::from);
            let stored = Stored {
                content_type: header(header::CONTENT_TYPE),
                etag: header(header::ETAG),
                body: String::from_utf8_lossy(&body).into_owned(),
            };
            match seal(&cipher, &stored) {
                Some(sealed) => store.finish_idempotency(&key_hash, parts.status.as_u16(), &sealed).await,
                None => store.release_idempotency(&key_hash).await,
            }
        } else {
            store.release_idempotency(&key_hash).await
        };
        if let Err(e) = outcome {
            tracing::warn!(error = %e, "cannot record the idempotent response");
        }
        Response::from_parts(parts, Body::from(body))
    });
    match task.await {
        Ok(response) => response,
        Err(e) => {
            tracing::error!(error = %e, "idempotent request failed");
            Problem::new(StatusCode::INTERNAL_SERVER_ERROR, "error", "the request failed").into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_responses_open_only_with_the_clients_key() {
        let stored = Stored { content_type: None, etag: None, body: "sk-lv-secret".into() };
        let right = cipher(b"pepper", "caller", "client-key").unwrap();
        let sealed = seal(&right, &stored).unwrap();
        assert!(!String::from_utf8_lossy(&sealed).contains("sk-lv-secret"));
        assert_eq!(open(&right, &sealed).unwrap().body, "sk-lv-secret");
        for wrong in [
            cipher(b"pepper", "caller", "other"),
            cipher(b"pepper", "other", "client-key"),
            cipher(b"other", "caller", "client-key"),
        ] {
            assert!(open(&wrong.unwrap(), &sealed).is_none());
        }
        assert!(open(&right, b"short").is_none());
    }
}
