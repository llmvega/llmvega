//! Auto-routers: model names that stand for a choice between model groups,
//! made by what each request asks. A `semantic` router embeds the prompt with its
//! `embedding_model` and goes to the route whose example phrases it most resembles, if any is
//! close enough; a `complexity` router judges by rules how hard the prompt is and goes to that
//! tier's model. Either goes to `default` when it cannot choose.
//!
//! The model chosen must be one the caller may use. The prompt's embedding is charged to the
//! caller, like any embedding; the example phrases are embedded once per instance, on first use,
//! at the gateway's own cost. A failed embedding does not fail the request: it goes to `default`.

use std::{collections::HashMap, sync::Arc};

use chrono::Utc;
use lv_config::{AutoRouterConfig, AutoRouterKind};
use lv_router::{
    ModelAccess,
    auto::{self, Tier},
};
use lv_types::{EmbeddingRequest, EmbeddingVector, ErrorKind, LvError};
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::{AppState, auth::AuthContext};

/// The most of a prompt that is embedded or judged.
const PROMPT_CHARS: usize = 8_000;

/// Each route's model and its examples' vectors.
type Examples = Arc<Vec<(String, Vec<Vec<f32>>)>>;

pub(crate) struct AutoRouter {
    config: AutoRouterConfig,
    /// Each route's model and its examples' vectors, once embedded.
    examples: Mutex<Option<Examples>>,
}

pub(crate) struct AutoRouters(HashMap<String, AutoRouter>);

impl AutoRouters {
    pub(crate) fn new(configs: &[AutoRouterConfig]) -> Option<Arc<Self>> {
        (!configs.is_empty()).then(|| {
            Arc::new(Self(
                configs
                    .iter()
                    .map(|c| (c.name.clone(), AutoRouter { config: c.clone(), examples: Mutex::new(None) }))
                    .collect(),
            ))
        })
    }

    pub(crate) fn is_router(&self, model: &str) -> bool {
        self.0.contains_key(model)
    }

    pub(crate) fn names(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(String::as_str)
    }
}

fn truncated(text: &str) -> &str {
    match text.char_indices().nth(PROMPT_CHARS) {
        Some((i, _)) => &text[..i],
        None => text,
    }
}

/// Where an auto-router sends this request: the access redirected to the model it chose. Other
/// models pass through unchanged.
pub(crate) async fn route(
    state: &Arc<AppState>,
    auth: &AuthContext,
    model: &str,
    raw: Option<&Value>,
    access: ModelAccess,
) -> Result<ModelAccess, LvError> {
    let Some(router) = state.auto_routers.as_ref().and_then(|r| r.0.get(model)) else { return Ok(access) };
    let text = raw.and_then(auto::prompt_text);
    let (chosen, why) = match (&router.config.kind, text.as_deref()) {
        (_, None) | (_, Some("")) => (router.config.default.clone(), "no prompt text".to_string()),
        (AutoRouterKind::Complexity, Some(text)) => {
            let (score, tier, held) = auto::complexity(truncated(text));
            let tiers = &router.config.tiers;
            let model = match tier {
                Tier::Reasoning => tiers.reasoning.as_ref().or(tiers.complex.as_ref()),
                Tier::Complex => tiers.complex.as_ref(),
                Tier::Medium => tiers.medium.as_ref(),
                Tier::Simple => tiers.simple.as_ref(),
            };
            let model = model.cloned().unwrap_or_else(|| router.config.default.clone());
            (model, format!("{} (score {score}: {})", tier.as_str(), held.join(", ")))
        }
        (AutoRouterKind::Semantic, Some(text)) => match semantic(state, auth, router, truncated(text)).await {
            Ok(Some((m, s))) => (m, format!("similarity {s:.3}")),
            Ok(None) => (router.config.default.clone(), "no route close enough".into()),
            Err(e) => {
                tracing::warn!(router = %model, why = %e.message, "an auto-router could not embed; using its default");
                (router.config.default.clone(), "embedding failed".into())
            }
        },
    };
    tracing::debug!(router = %model, chosen = %chosen, why = %why, "auto-routed");
    auth.check_model(&chosen).map_err(|_| {
        LvError::new(
            ErrorKind::PermissionDenied,
            format!("the auto-router `{model}` chose a model this caller may not use"),
        )
    })?;
    let access = access.redirected(model, &chosen);
    if state.engine.blocks_unpriced() && !state.engine.is_priced(&access.route(model)) {
        return Err(LvError::bad_request(format!(
            "the auto-router `{model}` chose `{chosen}`, which has no known price, and this gateway refuses unpriced models"
        ))
        .with_param("model"));
    }
    Ok(access)
}

async fn semantic(
    state: &Arc<AppState>,
    auth: &AuthContext,
    router: &AutoRouter,
    text: &str,
) -> Result<Option<(String, f32)>, LvError> {
    let examples = examples(state, router).await?;
    let started = Utc::now();
    let embedding_model = router.config.embedding_model.as_deref().unwrap_or_default();
    let req =
        EmbeddingRequest::from_openai(json!({"model": embedding_model, "input": [text], "encoding_format": "float"}))?;
    let done = state.engine.embed(&req, &ModelAccess::unrestricted()).await?;
    crate::vectors::charge(state, auth, &done.meta, ("embedding", &done.output.usage, &Default::default()), started)
        .await;
    let prompt = vector(done.output.data.into_iter().next())?;
    Ok(auto::closest(&prompt, &examples, router.config.threshold).map(|(m, s)| (m.to_string(), s)))
}

fn vector(v: Option<EmbeddingVector>) -> Result<Vec<f32>, LvError> {
    match v {
        Some(EmbeddingVector::Float(f)) if !f.is_empty() => Ok(f),
        _ => Err(LvError::new(ErrorKind::ApiConnection, "the embedding model's answer is not a list of numbers")),
    }
}

/// The routes' example vectors, embedded on first use. A failure is tried again next time.
async fn examples(state: &Arc<AppState>, router: &AutoRouter) -> Result<Examples, LvError> {
    let mut kept = router.examples.lock().await;
    if let Some(e) = kept.as_ref() {
        return Ok(e.clone());
    }
    let embedding_model = router.config.embedding_model.as_deref().unwrap_or_default();
    let mut out = Vec::new();
    for r in &router.config.routes {
        let req = EmbeddingRequest::from_openai(
            json!({"model": embedding_model, "input": r.utterances, "encoding_format": "float"}),
        )?;
        let done = state.engine.embed(&req, &ModelAccess::unrestricted()).await?;
        if done.output.data.len() != r.utterances.len() {
            return Err(LvError::new(
                ErrorKind::ApiConnection,
                "the embedding model answered for fewer texts than it was sent",
            ));
        }
        let vectors = done.output.data.into_iter().map(|v| vector(Some(v))).collect::<Result<Vec<_>, _>>()?;
        out.push((r.model.clone(), vectors));
    }
    let out = Arc::new(out);
    *kept = Some(out.clone());
    Ok(out)
}
