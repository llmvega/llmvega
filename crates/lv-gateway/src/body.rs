//! Reading a request's whole body in code that takes the request itself (middleware, or a handler
//! given the raw request). axum's `DefaultBodyLimit` binds only its extractors, so such a read
//! would otherwise take a body of any size into memory. This one keeps to the route's limit and
//! answers as axum's extractors do when it is passed.

use axum::{
    RequestExt,
    body::Bytes,
    extract::Request,
    http::{StatusCode, request::Parts},
    response::{IntoResponse, Response},
};

/// The request's parts and its body, or the answer to send when the body is too large (413) or
/// could not be read (400).
pub(crate) async fn read(request: Request) -> Result<(Parts, Bytes), Box<Response>> {
    let (parts, body) = request.with_limited_body().into_parts();
    match axum::body::to_bytes(body, usize::MAX).await {
        Ok(bytes) => Ok((parts, bytes)),
        Err(e) if too_large(&e) => Err(Box::new(
            (StatusCode::PAYLOAD_TOO_LARGE, "Failed to buffer the request body: length limit exceeded").into_response(),
        )),
        Err(_) => Err(Box::new((StatusCode::BAD_REQUEST, "the request body could not be read").into_response())),
    }
}

/// Whether reading stopped at the limit. The limit's error type belongs to a library the gateway
/// does not depend on directly, so it is known by its message, anywhere in the chain of causes.
fn too_large(e: &axum::Error) -> bool {
    let mut cause: &dyn std::error::Error = e;
    loop {
        if cause.to_string().ends_with("length limit exceeded") {
            return true;
        }
        match cause.source() {
            Some(next) => cause = next,
            None => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{extract::DefaultBodyLimit, routing::post};

    async fn reads(request: Request) -> Response {
        match read(request).await {
            Ok((_, bytes)) => bytes.len().to_string().into_response(),
            Err(refused) => *refused,
        }
    }

    #[tokio::test]
    async fn a_body_within_the_routes_limit_is_read_whole_and_a_larger_one_refused() {
        let app = axum::Router::new().route("/", post(reads)).layer(DefaultBodyLimit::max(1024));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        let client = reqwest::Client::new();
        let send = |n: usize| client.post(&url).body(vec![b'x'; n]).send();
        let within = send(1024).await.unwrap();
        assert_eq!(within.status(), StatusCode::OK);
        assert_eq!(within.text().await.unwrap(), "1024");
        let over = send(1025).await.unwrap();
        assert_eq!(over.status(), StatusCode::PAYLOAD_TOO_LARGE, "{:?}", over.text().await);
    }
}
