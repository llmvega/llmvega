//! Endpoints that tell callers about requests and models without calling a provider: a request's
//! token count, and what is known about the models a caller may use.

use std::sync::Arc;

use axum::{
    Json,
    body::Bytes,
    extract::{Extension, Query, State},
    response::{IntoResponse, Response},
};
use lv_types::LvError;
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::{AppState, AuthContext, handlers::ApiError};

/// Counts the tokens of a chat request's messages, or of a `prompt`, by estimate: about four
/// characters a token. Nothing is sent to a provider; for a provider's own count of an Anthropic
/// request there is `/v1/messages/count_tokens`.
pub async fn token_counter(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<Arc<AuthContext>>,
    body: Bytes,
) -> Response {
    match count(&state, &auth, &body) {
        Ok(v) => Json(v).into_response(),
        Err(e) => ApiError(e).into_response(),
    }
}

fn count(state: &AppState, auth: &AuthContext, body: &Bytes) -> Result<Value, LvError> {
    let raw: Value = serde_json::from_slice(body)
        .map_err(|e| LvError::bad_request(format!("request body is not valid JSON: {e}")))?;
    let model = raw
        .get("model")
        .and_then(Value::as_str)
        .filter(|m| !m.is_empty())
        .ok_or_else(|| LvError::bad_request("model: Field required").with_param("model"))?
        .to_string();
    auth.check_model(&model)?;
    let access = auth.model_access();
    let routed = access.route(&model);
    let text = match (raw.get("messages"), raw.get("prompt")) {
        (Some(_), _) => {
            let conv =
                lv_types::wire::openai_chat::decode_request(json!({"model": model, "messages": raw["messages"]}))?;
            conv.text_for_estimation()
        }
        (None, Some(Value::String(p))) => p.clone(),
        (None, Some(Value::Array(parts))) => parts.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("\n"),
        _ => return Err(LvError::bad_request("send `messages` or `prompt`").with_param("messages")),
    };
    let known = state.engine.has_model(&routed) || state.auto_routers.as_ref().is_some_and(|r| r.is_router(&model));
    if !known {
        return Err(
            LvError::new(lv_types::ErrorKind::NotFound, format!("model `{model}` does not exist")).with_param("model")
        );
    }
    Ok(json!({
        "total_tokens": lv_providers::exec::estimate_tokens(&text),
        "request_model": model,
        "model_used": routed,
        "tokenizer_type": "estimate",
    }))
}

#[derive(Debug, Deserialize)]
pub struct InfoQuery {
    /// One model's, in place of all.
    model: Option<String>,
}

/// What is known about each model the caller may use: its mode, context window, price per token as
/// charged here, and capabilities. How the gateway is arranged (deployments, addresses, tags) is
/// left out.
pub async fn model_info(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<Arc<AuthContext>>,
    Query(q): Query<InfoQuery>,
) -> Json<Value> {
    let per_token = |d: Option<Decimal>| d.map(|d| (d / Decimal::from(1_000_000)).normalize().to_string());
    let data: Vec<Value> = state
        .engine
        .catalogue()
        .into_iter()
        .filter(|e| q.model.as_deref().is_none_or(|m| m == e.name))
        .filter(|e| auth.can_use_model(&e.name))
        .map(|e| {
            let mut info = Map::new();
            info.insert("mode".into(), json!(crate::admin::hub::mode_name(e.mode)));
            info.insert("providers".into(), json!(e.providers));
            info.insert("max_input_tokens".into(), json!(e.max_input_tokens));
            info.insert("max_output_tokens".into(), json!(e.max_output_tokens));
            info.insert("input_cost_per_token".into(), json!(per_token(e.input_per_million)));
            info.insert("output_cost_per_token".into(), json!(per_token(e.output_per_million)));
            for s in &e.supports {
                info.insert(format!("supports_{s}"), Value::Bool(true));
            }
            json!({"model_name": e.name, "model_info": info})
        })
        .collect();
    Json(json!({"data": data}))
}
