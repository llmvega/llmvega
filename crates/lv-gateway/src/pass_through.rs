//! Pass-through routes: a provider's own API, or any other service, forwarded as the caller sent it.
//!
//! Everything under a route's path goes to the same path under the provider's API (or the route's
//! `target`), with the same method, query, headers and body. The gateway's key is taken out, and
//! the provider's credentials are put in: from a deployment of that provider, signed where the
//! provider signs requests (Bedrock), or the route's own headers. The answer comes back as the
//! provider gave it, streamed. What it used is read from it, whichever provider's format it is in,
//! and recorded and charged like any other call.
//!
//! Callers need the `pass_through` scope, or `pass_through:<route>`: a provider's own API reaches
//! models and features that the gateway's model allow-lists do not cover. Guardrails cannot look at
//! every provider's own format, so these routes are refused where guardrails apply.

use std::{sync::Arc, time::Duration};

use axum::{
    Extension, Router,
    body::{Body, to_bytes},
    extract::{Request, State},
    http::{HeaderName, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::any,
};
use futures::TryStreamExt;
use lv_config::PassThroughRoute;
use lv_types::{ErrorKind, LvError};
use serde_json::Value;

use crate::{AppState, AuthContext, metering, metering::PassThroughMeta};

/// Where a route's requests go.
#[derive(Debug, Clone)]
enum Upstream {
    /// A provider's API, with a deployment's address and credentials.
    Provider { provider: String, deployment_id: String },
    /// Any other service, with the route's own headers.
    Target(String),
}

/// Whether `scope` is `pass_through:<route>`, for a route name as configuration allows.
pub(crate) fn route_scope(scope: &str) -> bool {
    scope.strip_prefix("pass_through:").is_some_and(|name| {
        !name.is_empty() && name.len() <= 64 && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    })
}

/// A route, ready to serve.
#[derive(Debug)]
pub(crate) struct Route {
    name: String,
    path: String,
    upstream: Upstream,
    headers: Vec<(String, String)>,
    timeout: Option<Duration>,
}

/// The routes of `routes`, with each provider route's deployment found.
pub(crate) fn resolve(engine: &lv_core::Engine, routes: &[PassThroughRoute]) -> Result<Vec<Arc<Route>>, LvError> {
    routes
        .iter()
        .map(|r| {
            let upstream = match (&r.provider, &r.target) {
                (Some(provider), _) => Upstream::Provider {
                    provider: provider.clone(),
                    deployment_id: engine
                        .pass_through_deployment(provider, r.deployment.as_deref())
                        .map_err(|e| LvError::bad_request(format!("pass_through route `{}`: {}", r.name, e.message)))?,
                },
                (None, Some(target)) => Upstream::Target(target.trim_end_matches('/').to_string()),
                (None, None) => {
                    return Err(LvError::bad_request(format!("pass_through route `{}` has nowhere to go", r.name)));
                }
            };
            Ok(Arc::new(Route {
                name: r.name.clone(),
                path: r.path.clone(),
                upstream,
                headers: r.headers.iter().map(|(k, v)| (k.to_ascii_lowercase(), v.clone())).collect(),
                timeout: r.timeout_ms.map(Duration::from_millis),
            }))
        })
        .collect()
}

type St = State<Arc<AppState>>;
type Auth = Extension<Arc<AuthContext>>;

/// The routes, for the data plane: behind the key check, and recorded by [`metering::around`]. The
/// body is read here, up to `pass_through.max_request_bytes`.
pub(crate) fn router(state: &Arc<AppState>) -> Router<Arc<AppState>> {
    let mut router = Router::new();
    for route in state.pass_through.iter() {
        let (whole, under) = (route.clone(), route.clone());
        router = router
            .route(&route.path, any(move |st: St, auth: Auth, req: Request| handle(st, auth, whole.clone(), req)))
            .route(
                &format!("{}/{{*rest}}", route.path),
                any(move |st: St, auth: Auth, req: Request| handle(st, auth, under.clone(), req)),
            );
    }
    router
}

/// Headers that belong to one connection, or carry the caller's credentials for the gateway, or
/// are the gateway's own; none of them go on.
fn dropped_request_header(name: &str, key_headers: &[String]) -> bool {
    matches!(
        name,
        "host"
            | "connection"
            | "keep-alive"
            | "proxy-authorization"
            | "proxy-connection"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "content-length"
            | "authorization"
            | "x-api-key"
            | "api-key"
            | "x-goog-api-key"
            | "cookie"
            | "forwarded"
            | "x-amz-date"
            | "x-amz-security-token"
            | "x-amz-content-sha256"
            // So that what comes back can be read for its usage.
            | "accept-encoding"
    ) || name.starts_with("x-llmvega-")
        || name.starts_with("x-forwarded-")
        || key_headers.iter().any(|h| h.eq_ignore_ascii_case(name))
}

fn dropped_response_header(name: &str) -> bool {
    matches!(
        name,
        "connection"
            | "keep-alive"
            | "proxy-connection"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "content-length"
            | "set-cookie"
    )
}

/// The query as sent, less `key`, which Google's clients use for the gateway's key.
fn forwarded_query(query: Option<&str>) -> Option<String> {
    let kept: Vec<&str> =
        query?.split('&').filter(|p| !p.is_empty() && !p.starts_with("key=") && *p != "key").collect();
    (!kept.is_empty()).then(|| kept.join("&"))
}

fn percent_decoded(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        if bytes[i] == b'%'
            && let (Some(h), Some(l)) =
                (bytes.get(i + 1).copied().and_then(hex), bytes.get(i + 2).copied().and_then(hex))
        {
            out.push((h * 16 + l) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The model a request names, where it can be told: in the body for most APIs, in the path for
/// Gemini and Vertex (`models/<model>:<action>`), Bedrock (`model/<id>/<action>`) and Azure
/// (`deployments/<name>/...`).
fn model_of(provider: Option<&str>, path: &str, body: Option<&Value>) -> Option<String> {
    let segments: Vec<&str> = path.split('/').collect();
    let after = |name: &str| segments.iter().position(|s| *s == name).and_then(|at| segments.get(at + 1)).copied();
    let from_path = match provider {
        Some("gemini" | "vertex_ai") => {
            segments.iter().rev().find_map(|s| s.split_once(':').map(|(m, _)| m)).filter(|m| !m.is_empty())
        }
        Some("bedrock") => after("model"),
        Some("azure") => after("deployments"),
        _ => None,
    };
    let from_body = body.and_then(|b| b.get("model")).and_then(Value::as_str);
    from_body.or(from_path).filter(|m| !m.is_empty()).map(percent_decoded)
}

/// Usage a provider states in its response headers: Bedrock's InvokeModel and Converse do.
fn usage_in_headers(headers: &reqwest::header::HeaderMap) -> Option<lv_types::Usage> {
    let count = |name: &str| headers.get(name)?.to_str().ok()?.parse::<u64>().ok();
    let input = count("x-amzn-bedrock-input-token-count");
    let output = count("x-amzn-bedrock-output-token-count");
    (input.is_some() || output.is_some()).then(|| lv_types::Usage::new(input.unwrap_or(0), output.unwrap_or(0)))
}

fn error_response(state: &AppState, e: LvError) -> Response {
    crate::handlers::error_response(state, &crate::handlers::new_call_id(), e)
}

async fn handle(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<Arc<AuthContext>>,
    route: Arc<Route>,
    request: Request,
) -> Response {
    let headers = request.headers().clone();
    let peer = request.extensions().get::<axum::extract::ConnectInfo<std::net::SocketAddr>>().map(|c| c.0.ip());
    let client_ip = crate::auth::request_ip(&state, peer, &headers).map(|ip| ip.to_string());
    let (parts, body) = request.into_parts();
    let rest = parts.uri.path().strip_prefix(route.path.as_str()).unwrap_or_default().to_string();
    let path = match forwarded_query(parts.uri.query()) {
        Some(query) => format!("{rest}?{query}"),
        None => rest.clone(),
    };
    let body = match to_bytes(body, state.pass_through_max_bytes).await {
        Ok(body) => body,
        Err(_) => {
            return error_response(
                &state,
                LvError::bad_request(format!("the request body is larger than {} bytes", state.pass_through_max_bytes)),
            );
        }
    };
    let json: Option<Value> = serde_json::from_slice(&body).ok();
    let provider = match &route.upstream {
        Upstream::Provider { provider, .. } => Some(provider.as_str()),
        Upstream::Target(_) => None,
    };
    let model = model_of(provider, &rest, json.as_ref());
    if let Err(e) = admit(&state, &auth, &route, model.as_deref(), json.as_ref()).await {
        return error_response(&state, e);
    }
    let meta = PassThroughMeta {
        route: route.name.clone(),
        provider: provider.map(String::from),
        deployment_id: match &route.upstream {
            Upstream::Provider { deployment_id, .. } => Some(deployment_id.clone()),
            Upstream::Target(_) => None,
        },
        model: model.clone(),
    };
    let forwarded: Vec<(String, String)> = headers
        .iter()
        .filter(|(k, _)| !dropped_request_header(k.as_str(), &state.key_headers))
        .filter_map(|(k, v)| Some((k.as_str().to_string(), v.to_str().ok()?.to_string())))
        .collect();
    let method = parts.method.clone();
    let call = {
        let (state, auth, route) = (state.clone(), auth.clone(), route.clone());
        async move {
            let sent = send(&state, &route, method, &path, &forwarded, body).await;
            let upstream = match sent {
                Ok(upstream) => upstream,
                Err(e) => return error_response(&state, e),
            };
            if let Some(usage) = usage_in_headers(upstream.headers()) {
                metering::note_usage(&auth, &usage);
            }
            let mut response = Response::builder()
                .status(StatusCode::from_u16(upstream.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY));
            for (k, v) in upstream.headers() {
                if dropped_response_header(k.as_str()) {
                    continue;
                }
                if let (Ok(k), Ok(v)) =
                    (HeaderName::from_bytes(k.as_str().as_bytes()), HeaderValue::from_bytes(v.as_bytes()))
                {
                    response = response.header(k, v);
                }
            }
            let stream = upstream.bytes_stream().map_err(std::io::Error::other);
            let mut response =
                response.body(Body::from_stream(stream)).unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response());
            response.extensions_mut().insert(meta);
            response
        }
    };
    metering::around(state.clone(), auth, metering::Kind::PassThrough, client_ip, &headers, call).await
}

/// Checks that the caller may use the route, and its budgets and rate limits.
async fn admit(
    state: &AppState,
    auth: &AuthContext,
    route: &Route,
    model: Option<&str>,
    body: Option<&Value>,
) -> Result<(), LvError> {
    crate::metering::counts_as_call(auth);
    let named = format!("pass_through:{}", route.name);
    if !auth.is_master && !auth.scopes.iter().any(|s| s == "pass_through" || *s == named) {
        return Err(LvError::new(
            ErrorKind::PermissionDenied,
            format!("this key may not use pass-through routes (it needs the `pass_through` or `{named}` scope)"),
        ));
    }
    // What is counted against budgets and limits: the model, or else the route.
    let name = model.map(String::from).unwrap_or_else(|| format!("pass_through/{}", route.name));
    auth.note.record_request(&name, body, None);
    if crate::guardrails::apply_to(state, auth, &name) {
        return Err(LvError::bad_request(
            "guardrails apply to this key or model, and they cannot look at a provider's own API, so pass-through routes are not allowed here",
        ));
    }
    let checked = crate::budgets::check(state, auth, &name, auth.model_access()).await?;
    if !checked.delay.is_zero() {
        tokio::time::sleep(checked.delay).await;
    }
    crate::rate_limits::check(state, auth, &name, body).await?;
    Ok(())
}

async fn send(
    state: &AppState,
    route: &Route,
    method: Method,
    path: &str,
    headers: &[(String, String)],
    body: bytes::Bytes,
) -> Result<reqwest::Response, LvError> {
    let method = reqwest::Method::from_bytes(method.as_str().as_bytes())
        .map_err(|_| LvError::bad_request("unsupported method"))?;
    // The route's own headers come after the caller's, and before the provider's credentials.
    let mut sent: Vec<(String, String)> =
        headers.iter().filter(|(k, _)| !route.headers.iter().any(|(r, _)| r == k)).cloned().collect();
    sent.extend(route.headers.iter().cloned());
    match &route.upstream {
        Upstream::Provider { deployment_id, .. } => {
            state
                .engine
                .pass_through(&state.pass_through_client, deployment_id, method, path, &sent, body, route.timeout)
                .await
        }
        Upstream::Target(target) => {
            let url = format!("{target}/{}", path.trim_start_matches('/'));
            let timeout = route.timeout.unwrap_or(lv_providers::exec::DEFAULT_TIMEOUT);
            lv_providers::exec::send_as_sent(&state.pass_through_client, method, &url, &sent, &[], body, timeout)
                .await
                .map_err(|e| match e {
                    lv_providers::exec::SendFailure::Timeout => {
                        LvError::new(ErrorKind::Timeout, format!("no response after {}ms", timeout.as_millis()))
                    }
                    lv_providers::exec::SendFailure::Transport(e) => {
                        LvError::new(ErrorKind::ApiConnection, format!("the service could not be reached: {e}"))
                    }
                })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_model_is_found_where_each_api_puts_it() {
        let body = json!({"model": "gpt-4o"});
        assert_eq!(model_of(Some("openai"), "/v1/chat/completions", Some(&body)).as_deref(), Some("gpt-4o"));
        assert_eq!(
            model_of(Some("gemini"), "/v1beta/models/gemini-2.5-flash:generateContent", None).as_deref(),
            Some("gemini-2.5-flash")
        );
        assert_eq!(
            model_of(
                Some("vertex_ai"),
                "/v1/projects/p/locations/us-central1/publishers/google/models/gemini-2.5-pro:streamGenerateContent",
                None
            )
            .as_deref(),
            Some("gemini-2.5-pro")
        );
        assert_eq!(
            model_of(Some("bedrock"), "/model/anthropic.claude-3-5-sonnet-20240620-v1%3A0/converse", None).as_deref(),
            Some("anthropic.claude-3-5-sonnet-20240620-v1:0")
        );
        assert_eq!(
            model_of(Some("azure"), "/openai/deployments/my-gpt/chat/completions", Some(&json!({}))).as_deref(),
            Some("my-gpt")
        );
        assert_eq!(model_of(None, "/anything", None), None);
        assert_eq!(model_of(Some("openai"), "/v1/files", Some(&json!({"purpose": "batch"}))), None);
    }

    #[test]
    fn the_gateway_key_and_connection_headers_stay_here() {
        let configured = vec!["x-my-key".to_string()];
        for name in [
            "authorization",
            "x-api-key",
            "api-key",
            "x-goog-api-key",
            "x-my-key",
            "cookie",
            "host",
            "content-length",
            "x-llmvega-tags",
            "x-forwarded-for",
            "x-amz-date",
            "accept-encoding",
        ] {
            assert!(dropped_request_header(name, &configured), "{name}");
        }
        for name in ["content-type", "anthropic-version", "anthropic-beta", "openai-beta", "user-agent", "accept"] {
            assert!(!dropped_request_header(name, &configured), "{name}");
        }
        assert_eq!(forwarded_query(Some("alt=sse&key=sk-1")).as_deref(), Some("alt=sse"));
        assert_eq!(forwarded_query(Some("key=sk-1")), None);
        assert_eq!(forwarded_query(Some("api-version=2024-10-21")).as_deref(), Some("api-version=2024-10-21"));
        assert_eq!(forwarded_query(None), None);
    }
}
