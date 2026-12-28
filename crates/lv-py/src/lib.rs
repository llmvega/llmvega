//! Python bindings for the LLMVega core: the same router, provider adapters and prices as the
//! gateway, called from Python without one.
//!
//! The module (`llmvega._core`) is deliberately small and speaks JSON strings: the Python
//! package turns them into typed models and its own error classes. An [`Engine`] is built from a
//! configuration in the gateway's own format. Each call comes in a blocking form, which lets go of
//! the GIL while it waits, and an `a`-prefixed form that answers an asyncio awaitable. Failures
//! raise `CoreError` with `(code, message, status, provider, model, param, model_group,
//! deployment_id, retry_after)` as its arguments.

use std::{pin::Pin, sync::Arc};

use futures::{Stream, StreamExt};
use lv_config::Config;
use lv_core::{CostContext, Engine as CoreEngine, ExecMeta, ForwardBody};
use lv_providers::ProviderRegistry;
use lv_router::ModelAccess;
use lv_types::{
    EmbeddingRequest, LvError, OutputDelta, RerankRequest, Usage,
    wire::openai_chat::{self, ChunkEncoder},
};
use pyo3::{
    create_exception,
    exceptions::{PyException, PyStopAsyncIteration, PyValueError},
    prelude::*,
    types::PyBytes,
};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use tokio::sync::Mutex;

create_exception!(_core, CoreError, PyException, "A failure from the LLMVega core.");

fn runtime() -> &'static tokio::runtime::Runtime {
    pyo3_async_runtimes::tokio::get_runtime()
}

/// A core error as `CoreError`, its fields as the exception's arguments.
fn py_err(e: LvError) -> PyErr {
    let origin = e.origin.as_deref();
    CoreError::new_err((
        e.kind.code(),
        e.message.clone(),
        e.status(),
        e.provider.clone(),
        e.model.clone(),
        e.param.as_deref().map(String::from),
        origin.map(|o| o.model_group.clone()),
        origin.map(|o| o.deployment_id.clone()),
        e.retry_after.map(|d| d.as_secs_f64()),
    ))
}

fn parse(json: &str) -> PyResult<Value> {
    serde_json::from_str(json).map_err(|e| PyValueError::new_err(format!("not JSON: {e}")))
}

fn decimal(d: Decimal) -> String {
    d.normalize().to_string()
}

/// What the router said about a call, and what it cost.
fn meta_json(engine: &CoreEngine, meta: &ExecMeta, usage: &Usage, ctx: &CostContext<'_>) -> Value {
    let cost = engine.cost(meta, usage, ctx);
    json!({
        "model_group": meta.model_group,
        "deployment_id": meta.deployment_id,
        "attempts": meta.attempts,
        "fallbacks": meta.fallbacks,
        "cost": cost.as_ref().map(|c| decimal(c.total)),
        "cost_breakdown": cost,
    })
}

type Deltas = Pin<Box<dyn Stream<Item = Result<OutputDelta, LvError>> + Send>>;

/// A streamed chat completion: OpenAI chunks as JSON strings, by `next()` or `anext()`. The last
/// item has the call's `meta` (with its cost) available through `meta()`.
#[pyclass(module = "llmvega._core")]
struct ChatStream {
    inner: Arc<Mutex<StreamState>>,
}

struct StreamState {
    deltas: Deltas,
    encoder: ChunkEncoder,
    include_usage: bool,
    engine: Arc<CoreEngine>,
    meta: ExecMeta,
    usage: Usage,
    done: bool,
}

impl StreamState {
    /// The next chunk, or `None` at the end.
    async fn next_chunk(&mut self) -> Result<Option<String>, LvError> {
        while !self.done {
            match self.deltas.next().await {
                None => self.done = true,
                Some(Err(e)) => {
                    self.done = true;
                    return Err(e);
                }
                Some(Ok(delta)) => {
                    if let OutputDelta::Usage { usage } = &delta {
                        self.usage = *usage;
                        if !self.include_usage {
                            continue;
                        }
                    }
                    if let Some(chunk) = self.encoder.encode(&delta) {
                        return Ok(Some(chunk.to_string()));
                    }
                }
            }
        }
        Ok(None)
    }
}

#[pymethods]
impl ChatStream {
    /// The next chunk, blocking; `None` at the end.
    fn next(&self, py: Python<'_>) -> PyResult<Option<String>> {
        let inner = self.inner.clone();
        py.detach(|| runtime().block_on(async move { inner.lock().await.next_chunk().await })).map_err(py_err)
    }

    /// The next chunk, awaited; raises `StopAsyncIteration` at the end.
    fn anext<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let inner = self.inner.clone();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            match inner.lock().await.next_chunk().await.map_err(py_err)? {
                Some(chunk) => Ok(chunk),
                None => Err(PyStopAsyncIteration::new_err(())),
            }
        })
    }

    /// The call's model group, deployment and cost, as JSON; the cost once the stream has ended.
    fn meta(&self, py: Python<'_>) -> String {
        let inner = self.inner.clone();
        py.detach(|| {
            runtime().block_on(async move {
                let s = inner.lock().await;
                meta_json(&s.engine, &s.meta, &s.usage, &CostContext::default()).to_string()
            })
        })
    }
}

/// The router and providers, built from a configuration in the gateway's format (YAML or JSON).
#[pyclass(module = "llmvega._core", frozen)]
struct Engine {
    inner: Arc<CoreEngine>,
}

/// Runs a future to its end, letting go of the GIL meanwhile.
fn block<T: Send>(py: Python<'_>, fut: impl Future<Output = Result<T, LvError>> + Send) -> PyResult<T> {
    py.detach(|| runtime().block_on(fut)).map_err(py_err)
}

async fn chat(engine: Arc<CoreEngine>, request: Value) -> Result<(String, String), LvError> {
    let conv = openai_chat::decode_request(request)?;
    let out = engine.chat(&conv, &ModelAccess::unrestricted()).await?;
    let usage = out.output.usage.unwrap_or_default();
    let meta = meta_json(&engine, &out.meta, &usage, &CostContext::default());
    Ok((openai_chat::encode_response(&out.output).to_string(), meta.to_string()))
}

async fn chat_stream(engine: Arc<CoreEngine>, request: Value) -> Result<ChatStream, LvError> {
    let conv = openai_chat::decode_request(request)?;
    let out = engine.chat_stream(&conv, &ModelAccess::unrestricted()).await?;
    let state = StreamState {
        deltas: out.stream,
        encoder: ChunkEncoder::default(),
        include_usage: conv.stream_include_usage,
        engine,
        meta: out.meta,
        usage: Usage::default(),
        done: false,
    };
    Ok(ChatStream { inner: Arc::new(Mutex::new(state)) })
}

async fn embed(engine: Arc<CoreEngine>, request: Value) -> Result<(String, String), LvError> {
    let req = EmbeddingRequest::from_openai(request)?;
    let out = engine.embed(&req, &ModelAccess::unrestricted()).await?;
    let meta = meta_json(&engine, &out.meta, &out.output.usage, &CostContext::default());
    Ok((out.output.to_openai().to_string(), meta.to_string()))
}

async fn rerank(engine: Arc<CoreEngine>, request: Value) -> Result<(String, String), LvError> {
    let req = RerankRequest::from_json(request)?;
    let out = engine.rerank(&req, &ModelAccess::unrestricted()).await?;
    let ctx = CostContext { queries: 1, ..Default::default() };
    let meta = meta_json(&engine, &out.meta, &Usage::default(), &ctx);
    Ok((out.output.to_json(&req).to_string(), meta.to_string()))
}

/// Sends an OpenAI-shaped JSON request to a model's deployments at `path` (such as
/// `images/generations` or `audio/speech`), answering the body, its content type and the meta.
async fn forward(
    engine: Arc<CoreEngine>,
    model: String,
    path: String,
    request: Value,
) -> Result<(Vec<u8>, Option<String>, String), LvError> {
    let out = engine.forward(&model, &path, &ForwardBody::Json(request), &ModelAccess::unrestricted()).await?;
    let mut body = Vec::new();
    let mut stream = out.response.body;
    while let Some(chunk) = stream.next().await {
        body.extend_from_slice(&chunk?);
    }
    let meta = meta_json(&engine, &out.meta, &Usage::default(), &CostContext::default());
    Ok((body, out.response.content_type, meta.to_string()))
}

#[pymethods]
impl Engine {
    /// Builds the engine from configuration text; `${VAR}` references read the environment.
    #[new]
    fn new(py: Python<'_>, config: &str) -> PyResult<Self> {
        let cfg = Config::from_yaml(config, &|name| std::env::var(name).ok())
            .map_err(|e| PyValueError::new_err(format!("invalid configuration: {e}")))?;
        let engine = py.detach(|| {
            let _guard = runtime().enter();
            CoreEngine::from_config(&cfg, &ProviderRegistry::builtin())
        });
        Ok(Self { inner: Arc::new(engine.map_err(py_err)?) })
    }

    /// The model groups it routes to.
    fn models(&self) -> Vec<String> {
        self.inner.models()
    }

    fn chat(&self, py: Python<'_>, request: &str) -> PyResult<(String, String)> {
        let request = parse(request)?;
        block(py, chat(self.inner.clone(), request))
    }

    fn achat<'py>(&self, py: Python<'py>, request: &str) -> PyResult<Bound<'py, PyAny>> {
        let (engine, request) = (self.inner.clone(), parse(request)?);
        pyo3_async_runtimes::tokio::future_into_py(py, async move { chat(engine, request).await.map_err(py_err) })
    }

    fn chat_stream(&self, py: Python<'_>, request: &str) -> PyResult<ChatStream> {
        let request = parse(request)?;
        block(py, chat_stream(self.inner.clone(), request))
    }

    fn achat_stream<'py>(&self, py: Python<'py>, request: &str) -> PyResult<Bound<'py, PyAny>> {
        let (engine, request) = (self.inner.clone(), parse(request)?);
        pyo3_async_runtimes::tokio::future_into_py(
            py,
            async move { chat_stream(engine, request).await.map_err(py_err) },
        )
    }

    fn embed(&self, py: Python<'_>, request: &str) -> PyResult<(String, String)> {
        let request = parse(request)?;
        block(py, embed(self.inner.clone(), request))
    }

    fn aembed<'py>(&self, py: Python<'py>, request: &str) -> PyResult<Bound<'py, PyAny>> {
        let (engine, request) = (self.inner.clone(), parse(request)?);
        pyo3_async_runtimes::tokio::future_into_py(py, async move { embed(engine, request).await.map_err(py_err) })
    }

    fn rerank(&self, py: Python<'_>, request: &str) -> PyResult<(String, String)> {
        let request = parse(request)?;
        block(py, rerank(self.inner.clone(), request))
    }

    fn arerank<'py>(&self, py: Python<'py>, request: &str) -> PyResult<Bound<'py, PyAny>> {
        let (engine, request) = (self.inner.clone(), parse(request)?);
        pyo3_async_runtimes::tokio::future_into_py(py, async move { rerank(engine, request).await.map_err(py_err) })
    }

    fn forward<'py>(
        &self,
        py: Python<'py>,
        model: String,
        path: String,
        request: &str,
    ) -> PyResult<(Bound<'py, PyBytes>, Option<String>, String)> {
        let request = parse(request)?;
        let (body, content_type, meta) = block(py, forward(self.inner.clone(), model, path, request))?;
        Ok((PyBytes::new(py, &body), content_type, meta))
    }

    fn aforward<'py>(
        &self,
        py: Python<'py>,
        model: String,
        path: String,
        request: &str,
    ) -> PyResult<Bound<'py, PyAny>> {
        let (engine, request) = (self.inner.clone(), parse(request)?);
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let (body, content_type, meta) = forward(engine, model, path, request).await.map_err(py_err)?;
            Python::attach(|py| Ok((PyBytes::new(py, &body).unbind(), content_type, meta)))
        })
    }
}

// ---------------------------------------------------------------------------------------------
// Prices
// ---------------------------------------------------------------------------------------------

/// A model's catalog entry as JSON: by `provider/model`, or by the model's own name when the
/// catalog lists it under that provider (or under any, with no provider given).
#[pyfunction]
#[pyo3(signature = (model, provider = None))]
fn model_info(model: &str, provider: Option<&str>) -> Option<String> {
    let catalog = lv_core::Catalog::builtin();
    let entry = match provider {
        Some(p) => catalog.find(p, model),
        None => catalog.get(model).cloned(),
    }?;
    let mut v = serde_json::to_value(&*entry).ok()?;
    v["key"] = json!(model);
    Some(v.to_string())
}

/// Every catalog entry, as one JSON object keyed by name.
#[pyfunction]
fn catalog_json() -> String {
    let all: serde_json::Map<String, Value> = lv_core::Catalog::builtin()
        .iter()
        .filter_map(|(k, v)| Some((k.clone(), serde_json::to_value(&**v).ok()?)))
        .collect();
    Value::Object(all).to_string()
}

/// What a call cost by a catalog entry (as JSON, such as one from `model_info` or registered by
/// the caller), its usage and what else it consumed. Answers the cost breakdown as JSON, with
/// amounts as decimal strings.
#[pyfunction]
#[pyo3(signature = (entry, usage, seconds = None, images = 0, characters = 0, pages = 0, queries = 0, service_tier = None))]
#[allow(clippy::too_many_arguments)]
fn cost_of(
    entry: &str,
    usage: &str,
    seconds: Option<&str>,
    images: u64,
    characters: u64,
    pages: u64,
    queries: u64,
    service_tier: Option<&str>,
) -> PyResult<String> {
    let entry: lv_core::PriceEntry =
        serde_json::from_str(entry).map_err(|e| PyValueError::new_err(format!("not a price entry: {e}")))?;
    let u = parse(usage)?;
    let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
    let usage = Usage {
        prompt_tokens: n("prompt_tokens"),
        completion_tokens: n("completion_tokens"),
        total_tokens: n("prompt_tokens") + n("completion_tokens"),
        cache_read_tokens: n("cache_read_tokens"),
        cache_write_tokens: n("cache_write_tokens"),
        reasoning_tokens: n("reasoning_tokens"),
        ..Default::default()
    };
    let seconds = match seconds {
        Some(s) => s.parse().map_err(|_| PyValueError::new_err("`seconds` is a number"))?,
        None => Decimal::ZERO,
    };
    let ctx = CostContext { service_tier, images, seconds, characters, pages, queries, ..Default::default() };
    Ok(serde_json::to_string(&entry.cost(&usage, &ctx)).unwrap_or_default())
}

/// About how many tokens a text is (four characters to a token), as the core estimates when a
/// provider reports none.
#[pyfunction]
fn estimate_tokens(text: &str) -> u64 {
    lv_providers::exec::estimate_tokens(text)
}

#[pymodule]
fn _core(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<Engine>()?;
    m.add_class::<ChatStream>()?;
    m.add("CoreError", m.py().get_type::<CoreError>())?;
    m.add_function(wrap_pyfunction!(model_info, m)?)?;
    m.add_function(wrap_pyfunction!(catalog_json, m)?)?;
    m.add_function(wrap_pyfunction!(cost_of, m)?)?;
    m.add_function(wrap_pyfunction!(estimate_tokens, m)?)?;
    Ok(())
}
