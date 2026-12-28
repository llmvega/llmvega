//! The model hub, a catalogue of the models callers can name with what they can do and cost, and
//! the request debugger, which shows what each deployment would be sent for an input.

use std::sync::Arc;

use axum::{Json, extract::State, response::IntoResponse};
use lv_core::{CatalogueEntry, RequestPreview};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{ApiResult, Principal, Problem, Res, ok};
use crate::AppState;

type St = State<Arc<AppState>>;

/// One model as callers name it.
#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct HubModel {
    /// The name to ask for; a name ending or starting with `*` stands for many.
    name: String,
    /// What it is for, from the configuration file or set while running.
    description: Option<String>,
    /// `chat`, `embedding` or `rerank`.
    mode: String,
    providers: Vec<String>,
    /// How many deployments serve it; requests are spread and fail over between them.
    deployments: usize,
    max_input_tokens: Option<u64>,
    max_output_tokens: Option<u64>,
    /// What a million input tokens cost, for its cheapest priced deployment, as charged here
    /// (decimal text, in US dollars). Absent when no deployment has a price.
    input_per_million: Option<String>,
    output_per_million: Option<String>,
    /// What all of its priced deployments support, such as `vision` or `function_calling`.
    supports: Vec<String>,
    tags: Vec<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct Hub {
    data: Vec<HubModel>,
    /// Whether this catalogue is also served to anyone at `/public/model_hub`.
    public: bool,
}

pub(crate) fn mode_name(mode: lv_config::DeploymentMode) -> &'static str {
    match mode {
        lv_config::DeploymentMode::Chat => "chat",
        lv_config::DeploymentMode::Embedding => "embedding",
        lv_config::DeploymentMode::Rerank => "rerank",
    }
}

fn hub_model(st: &AppState, e: CatalogueEntry) -> HubModel {
    HubModel {
        description: st.group_description(&e.name),
        mode: mode_name(e.mode).to_string(),
        providers: e.providers,
        deployments: e.deployments,
        max_input_tokens: e.max_input_tokens,
        max_output_tokens: e.max_output_tokens,
        input_per_million: e.input_per_million.map(|d| d.to_string()),
        output_per_million: e.output_per_million.map(|d| d.to_string()),
        supports: e.supports,
        tags: e.tags,
        name: e.name,
    }
}

/// The catalogue for anyone signed in, or any key that may read models.
pub(crate) async fn hub(State(st): St, p: Principal) -> ApiResult {
    if !p.key_allows("models:read") {
        return Err(Problem::forbidden("read the model hub with this key"));
    }
    let data = st.engine.catalogue().into_iter().map(|e| hub_model(&st, e)).collect();
    ok(Hub { data, public: st.model_hub.public })
}

/// The catalogue for anyone at all, when `model_hub.public` is on, without the models it hides
/// and without tags or how many deployments each has, which say how the gateway is arranged.
pub(crate) async fn public_hub(State(st): St) -> axum::response::Response {
    if !st.model_hub.public {
        return Problem::not_found().into_response();
    }
    let data: Vec<HubModel> = st
        .engine
        .catalogue()
        .into_iter()
        .filter(|e| st.model_hub.shows(&e.name))
        .map(|e| HubModel { tags: Vec::new(), deployments: 0, ..hub_model(&st, e) })
        .collect();
    let mut resp = Json(json!({"data": data, "public": true})).into_response();
    resp.headers_mut().insert("cache-control", axum::http::HeaderValue::from_static("public, max-age=60"));
    resp
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PreviewBody {
    /// A chat completion request in OpenAI's format, as a client would send it; its `model` names
    /// the model group.
    request: Value,
}

/// What one deployment would be sent.
#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct DeploymentRequest {
    deployment: String,
    provider: String,
    model: String,
    /// The request, when it could be built.
    method: Option<String>,
    /// With any secret in it, such as a key in the query, reading `(hidden)`.
    url: Option<String>,
    /// Every credential, and any header that may carry one, reads `(hidden)`.
    headers: Vec<(String, String)>,
    body: Option<Value>,
    /// Parts of the input this provider cannot take, which are left out.
    dropped: Vec<String>,
    /// Features this provider is given another way.
    emulated: Vec<String>,
    /// Why the request could not be built, when it could not.
    error: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct Preview {
    model: String,
    /// One per deployment, in the order they are configured. Which is called depends on routing.
    deployments: Vec<DeploymentRequest>,
}

fn deployment_request(r: RequestPreview) -> DeploymentRequest {
    let base = |error: Option<String>| DeploymentRequest {
        deployment: r.deployment.clone(),
        provider: r.provider.clone(),
        model: r.model.clone(),
        method: None,
        url: None,
        headers: Vec::new(),
        body: None,
        dropped: Vec::new(),
        emulated: Vec::new(),
        error,
    };
    match r.request.clone() {
        Ok(req) => DeploymentRequest {
            method: Some(req.method.to_string()),
            url: Some(req.url),
            headers: req.headers,
            body: Some(req.body),
            dropped: req.dropped,
            emulated: req.emulated,
            ..base(None)
        },
        Err(e) => base(Some(e)),
    }
}

/// Builds the provider request for each deployment of a model, without sending anything. What
/// the gateway does before that (a key's aliases, guardrails, plugins) is not applied.
pub(crate) async fn preview(State(st): St, p: Principal, Json(b): Json<PreviewBody>) -> ApiResult {
    p.require("models:read", "models:read", Res::Instance)?;
    let conv = lv_types::wire::openai_chat::decode_request(b.request).map_err(|e| Problem::invalid(e.message))?;
    let Some(previews) = st.engine.preview_chat(&conv) else {
        return Err(Problem::invalid(format!("no model is named `{}`", conv.model)));
    };
    ok(Preview { model: conv.model, deployments: previews.into_iter().map(deployment_request).collect() })
}
