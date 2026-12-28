//! Admission control: with `server.max_in_flight` set, data-plane requests past that many at once
//! are answered 503 straight away, with `Retry-After`, rather than left to slow every request down.
//! A request counts until its response has been sent; a stream, until it ends.

use std::{sync::Arc, time::Duration};

use axum::{
    body::Body,
    extract::{Request, State},
    middleware::Next,
    response::{IntoResponse, Response},
};
use futures::StreamExt;
use lv_types::{ErrorKind, LvError};

use crate::{AppState, handlers::ApiError};

pub(crate) async fn layer(State(state): State<Arc<AppState>>, req: Request, next: Next) -> Response {
    let Some(slots) = &state.admission else {
        return next.run(req).await;
    };
    let Ok(slot) = slots.clone().try_acquire_owned() else {
        tracing::warn!("at server.max_in_flight: a request was turned away");
        let e = LvError::new(ErrorKind::ServiceUnavailable, "the gateway is at capacity; try again shortly")
            .with_retry_after(Some(Duration::from_secs(1)));
        return ApiError(e).into_response();
    };
    let (parts, body) = next.run(req).await.into_parts();
    // The slot goes with the body, so it is held until the last of it is sent.
    let body = body.into_data_stream().map(move |chunk| {
        let _held = &slot;
        chunk
    });
    Response::from_parts(parts, Body::from_stream(body))
}
