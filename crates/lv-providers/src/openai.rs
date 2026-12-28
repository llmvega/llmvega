//! OpenAI and every OpenAI-compatible provider.
//!
//! One adapter type serves all of them; per-provider differences are data ([`OpenAiQuirks`]),
//! loaded for compatible providers from `config/providers.toml`.

use std::{sync::Arc, time::Duration};

use lv_http::SseEvent;
use lv_types::{
    Conversation, EmbeddingInput, EmbeddingOutput, EmbeddingRequest, EmbeddingVector, ErrorKind, LvError, ModelOutput,
    OutputDelta, RerankOutput, RerankRequest, RerankResult, TransformReport,
    wire::openai_chat::{self, ChunkParser, EncodeOptions},
};
use serde_json::{Value, json};

use crate::{HttpRequest, NativeApi, ProviderAdapter, StreamParser, Target, errors, join_url, resolve_api_key};

#[derive(Debug, Clone)]
pub struct OpenAiQuirks {
    /// Send `max_completion_tokens` instead of `max_tokens`.
    pub use_max_completion_tokens: bool,
    pub supports_top_k: bool,
    pub supports_embeddings: bool,
    /// The provider requires an API key (local servers usually do not).
    pub auth_required: bool,
    /// Header carrying the key: `authorization` (as `Bearer <key>`) or a raw header such as `api-key`.
    pub auth_header: String,
    /// Static query string appended to every URL (e.g. `api-version=…`).
    pub query: Option<String>,
    /// The shape of the provider's rerank endpoint, if it has one.
    pub rerank: Option<RerankStyle>,
    /// The rerank endpoint's path under the API base.
    pub rerank_path: String,
    /// The field that carries `dimensions` in an embedding request (Voyage: `output_dimension`).
    pub dimensions_field: String,
    /// Whether an embedding request may carry `user`.
    pub embedding_user: bool,
}

/// How a provider's rerank endpoint is asked and answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RerankStyle {
    /// `{model, query, documents, top_n, return_documents}`, answered with `results` (or `data`) of
    /// `{index, relevance_score}`: Jina, Together, Infinity, Fireworks, Cohere on Azure.
    Cohere,
    /// `{model, query, documents, top_k}`, answered with `data` of `{index, relevance_score}`.
    Voyage,
}

impl RerankStyle {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "cohere" => Some(Self::Cohere),
            "voyage" => Some(Self::Voyage),
            _ => None,
        }
    }
}

impl Default for OpenAiQuirks {
    fn default() -> Self {
        Self {
            use_max_completion_tokens: false,
            supports_top_k: false,
            supports_embeddings: true,
            auth_required: true,
            auth_header: "authorization".into(),
            query: None,
            rerank: None,
            rerank_path: "rerank".into(),
            dimensions_field: "dimensions".into(),
            embedding_user: true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct OpenAiAdapter {
    id: String,
    default_base: Option<String>,
    api_key_env: Option<String>,
    quirks: OpenAiQuirks,
    /// Azure OpenAI: deployment-based URLs, `api-version`, `api-key` header, Entra ID tokens.
    azure: Option<Arc<crate::auth::AzureEntra>>,
}

const AZURE_DEFAULT_API_VERSION: &str = "2024-10-21";

impl OpenAiAdapter {
    pub fn new(
        id: impl Into<String>,
        default_base: Option<String>,
        api_key_env: Option<String>,
        quirks: OpenAiQuirks,
    ) -> Self {
        Self { id: id.into(), default_base, api_key_env, quirks, azure: None }
    }

    /// Azure OpenAI. The deployment `model` is the Azure deployment name; `api_base` is the
    /// resource endpoint (`https://<resource>.openai.azure.com`). Auth uses `api_key` /
    /// `AZURE_API_KEY` (`api-key` header), an Entra ID client-credentials flow
    /// (`azure_tenant_id` / `azure_client_id` / `azure_client_secret`), or a token in `AZURE_AD_TOKEN`.
    pub fn azure() -> Self {
        Self {
            id: "azure".into(),
            default_base: None,
            api_key_env: Some("AZURE_API_KEY".into()),
            quirks: OpenAiQuirks::default(),
            azure: Some(Arc::default()),
        }
    }

    fn url(&self, target: &Target, path: &str) -> Result<String, LvError> {
        let base = self.base(target)?;
        if self.azure.is_none() {
            let url = join_url(&base, path);
            return Ok(match &self.quirks.query {
                Some(q) => format!("{url}{}{q}", if url.contains('?') { '&' } else { '?' }),
                None => url,
            });
        }
        let version = target.api_version.as_deref().unwrap_or(AZURE_DEFAULT_API_VERSION);
        // A path may carry its own query, which the version joins.
        let (path, query) = match path.split_once('?') {
            Some((p, q)) => (p, format!("api-version={version}&{q}")),
            None => (path, format!("api-version={version}")),
        };
        // Files and batches belong to the resource, not to one deployment.
        if path == "files" || path == "batches" || path.starts_with("files/") || path.starts_with("batches/") {
            return Ok(format!("{}/openai/{path}?{query}", base.trim_end_matches('/')));
        }
        let deployment = crate::sigv4::uri_encode(&target.model, false);
        Ok(format!("{}/openai/deployments/{deployment}/{path}?{query}", base.trim_end_matches('/')))
    }

    /// The first-party OpenAI API.
    pub fn openai() -> Self {
        Self::new(
            "openai",
            Some("https://api.openai.com/v1".into()),
            Some("OPENAI_API_KEY".into()),
            OpenAiQuirks { use_max_completion_tokens: true, ..Default::default() },
        )
    }

    fn base(&self, target: &Target) -> Result<String, LvError> {
        let base = target.api_base.clone().or_else(|| self.default_base.clone()).ok_or_else(|| {
            LvError::bad_request(format!("provider `{}` requires `api_base` on the deployment", self.id))
                .with_provider(&self.id)
        })?;
        expand_template(&base, target).map_err(|e| e.with_provider(&self.id))
    }

    fn headers(&self, target: &Target) -> Result<Vec<(String, String)>, LvError> {
        let mut headers = vec![("content-type".to_string(), "application/json".to_string())];
        let ad_token = || std::env::var("AZURE_AD_TOKEN").ok().filter(|t| !t.is_empty());
        match resolve_api_key(target, self.api_key_env.as_deref()) {
            Some(key) if self.azure.is_some() => headers.push(("api-key".into(), key)),
            None if self.azure.is_some() && target.credential("access_token").is_some() => headers.push((
                "authorization".into(),
                format!("Bearer {}", target.credential("access_token").unwrap_or_default()),
            )),
            None if self.azure.is_some() && ad_token().is_some() => {
                headers.push(("authorization".into(), format!("Bearer {}", ad_token().unwrap_or_default())))
            }
            Some(key) if self.quirks.auth_header == "authorization" => {
                headers.push(("authorization".into(), format!("Bearer {key}")))
            }
            Some(key) => headers.push((self.quirks.auth_header.clone(), key)),
            None if self.quirks.auth_required => {
                return Err(LvError::new(
                    ErrorKind::Authentication,
                    format!(
                        "no API key for provider `{}`: set `api_key` on the deployment{}",
                        self.id,
                        self.api_key_env
                            .as_ref()
                            .map(|e| format!(" or the {e} environment variable"))
                            .unwrap_or_default()
                    ),
                )
                .with_provider(&self.id));
            }
            None => {}
        }
        headers.extend(target.headers.iter().map(|(k, v)| (k.to_lowercase(), v.clone())));
        Ok(headers)
    }
}

/// Expands `${NAME}` in a base URL from the deployment's credentials (`name` lowercased) or the
/// environment, e.g. `https://api.cloudflare.com/client/v4/accounts/${CLOUDFLARE_ACCOUNT_ID}/ai/v1`.
fn expand_template(base: &str, target: &Target) -> Result<String, LvError> {
    let mut out = String::new();
    let mut rest = base;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let end =
            rest[start..].find('}').ok_or_else(|| LvError::bad_request(format!("unterminated `${{` in `{base}`")))?
                + start;
        let name = &rest[start + 2..end];
        let value = target
            .credential(&name.to_lowercase())
            .or_else(|| std::env::var(name).ok().filter(|v| !v.is_empty()))
            .ok_or_else(|| {
                LvError::bad_request(format!(
                    "`{name}` is required: set credentials.{} or the {name} environment variable",
                    name.to_lowercase()
                ))
            })?;
        out.push_str(&value);
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

impl ProviderAdapter for OpenAiAdapter {
    fn requires_credentials(&self) -> bool {
        self.quirks.auth_required
    }

    fn default_address_is_public(&self) -> bool {
        // No default, a template or a local address all mean the caller decides where this goes.
        self.default_base.as_deref().is_some_and(|base| {
            base.starts_with("https://")
                && !base.contains("${")
                && !base.contains("localhost")
                && !base.contains("127.0.0.1")
        })
    }

    fn id(&self) -> &str {
        &self.id
    }

    fn build_chat(
        &self,
        conv: &Conversation,
        target: &Target,
        report: &mut TransformReport,
    ) -> Result<HttpRequest, LvError> {
        let opts = EncodeOptions {
            provider: &self.id,
            model: &target.model,
            passthrough_extra_params: true,
            use_max_completion_tokens: self.quirks.use_max_completion_tokens,
            supports_top_k: self.quirks.supports_top_k,
        };
        Ok(HttpRequest {
            url: self.url(target, "chat/completions")?,
            headers: self.headers(target)?,
            body: openai_chat::encode_request(conv, &opts, report),
        })
    }

    fn credential_source(&self) -> Option<&dyn crate::auth::CredentialSource> {
        self.azure.as_deref().map(|a| a as &dyn crate::auth::CredentialSource)
    }

    fn supports_native(&self, api: NativeApi, path: &str) -> bool {
        // Most OpenAI-compatible servers implement chat, completions and embeddings but not the
        // Responses API; only first-party OpenAI and Azure are assumed to serve it.
        api == NativeApi::OpenAi && (path != "responses" || self.id == "openai" || self.azure.is_some())
    }

    fn openai_endpoint(&self, target: &Target, path: &str) -> Result<(String, Vec<(String, String)>), LvError> {
        Ok((self.url(target, path)?, self.headers(target)?))
    }

    fn realtime_endpoint(&self, target: &Target, query: &str) -> Result<(String, Vec<(String, String)>), LvError> {
        if self.id != "openai" && self.azure.is_none() {
            return Err(LvError::new(
                ErrorKind::UnsupportedParams,
                format!("provider `{}` has no Realtime API; use an OpenAI or Azure OpenAI deployment", self.id),
            ));
        }
        let base = self.base(target)?;
        let base = base.trim_end_matches('/');
        let ws = match base.split_once("://") {
            Some(("https", rest)) => format!("wss://{rest}"),
            Some(("http", rest)) => format!("ws://{rest}"),
            _ => {
                return Err(LvError::bad_request(format!("`{base}` is not an http(s) address")).with_provider(&self.id));
            }
        };
        let model = crate::sigv4::uri_encode(&target.model, false);
        let mut url = if self.azure.is_some() {
            let version = target.api_version.as_deref().unwrap_or(AZURE_DEFAULT_API_VERSION);
            format!("{ws}/openai/realtime?api-version={version}&deployment={model}")
        } else {
            format!("{ws}/realtime?model={model}")
        };
        if !query.is_empty() {
            url.push('&');
            url.push_str(query);
        }
        Ok((url, crate::without_content_type(self.headers(target)?)))
    }

    fn pass_through(
        &self,
        target: &Target,
        _method: &str,
        path: &str,
        _body: &[u8],
    ) -> Result<(String, Vec<(String, String)>), LvError> {
        if self.id != "openai" && self.azure.is_none() {
            return Err(LvError::new(
                ErrorKind::UnsupportedParams,
                format!("provider `{}` cannot be passed through", self.id),
            ));
        }
        // The API's root, without the version the adapter's own calls add: OpenAI's clients put
        // `/v1` in their base address, and Azure's go under the resource with `/openai/...`.
        let base = self.base(target)?;
        let base = base.trim_end_matches('/');
        let root = if self.azure.is_some() { base } else { base.strip_suffix("/v1").unwrap_or(base) };
        Ok((join_url(root, path), crate::without_content_type(self.headers(target)?)))
    }

    fn parse_chat(&self, body: &Value, _target: &Target) -> Result<ModelOutput, LvError> {
        openai_chat::parse_response(body).map_err(|e| e.with_provider(&self.id))
    }

    fn stream_parser(&self, _target: &Target) -> Box<dyn StreamParser> {
        Box::new(OpenAiStreamParser { provider: self.id.clone(), inner: ChunkParser::default() })
    }

    fn classify_error(&self, status: u16, retry_after: Option<Duration>, body: &str) -> LvError {
        errors::from_openai_style(&self.id, status, retry_after, body)
    }

    fn build_embedding(&self, req: &EmbeddingRequest, target: &Target) -> Result<HttpRequest, LvError> {
        if !self.quirks.supports_embeddings {
            return Err(LvError::new(
                ErrorKind::UnsupportedParams,
                format!("provider `{}` does not support embeddings", self.id),
            ));
        }
        let input: Vec<Value> = req
            .inputs
            .iter()
            .map(|i| match i {
                EmbeddingInput::Text(t) => json!(t),
                EmbeddingInput::Tokens(t) => json!(t),
            })
            .collect();
        let mut body = json!({"model": target.model, "input": input});
        if let Some(d) = req.dimensions {
            body[self.quirks.dimensions_field.as_str()] = d.into();
        }
        if let Some(f) = &req.encoding_format {
            body["encoding_format"] = f.clone().into();
        }
        if let Some(u) = req.user.as_ref().filter(|_| self.quirks.embedding_user) {
            body["user"] = u.clone().into();
        }
        for (k, v) in &req.extra_params {
            body[k] = v.clone();
        }
        Ok(HttpRequest { url: self.url(target, "embeddings")?, headers: self.headers(target)?, body })
    }

    fn parse_embedding(&self, body: &Value, _target: &Target) -> Result<EmbeddingOutput, LvError> {
        let data = body
            .get("data")
            .and_then(Value::as_array)
            .ok_or_else(|| LvError::internal("embedding response has no `data`").with_provider(&self.id))?;
        let mut items: Vec<(u64, EmbeddingVector)> = data
            .iter()
            .enumerate()
            .map(|(i, d)| {
                let index = d.get("index").and_then(Value::as_u64).unwrap_or(i as u64);
                let vector = match d.get("embedding") {
                    Some(Value::String(s)) => EmbeddingVector::Base64(s.clone()),
                    Some(Value::Array(a)) => {
                        EmbeddingVector::Float(a.iter().filter_map(Value::as_f64).map(|f| f as f32).collect())
                    }
                    _ => EmbeddingVector::Float(vec![]),
                };
                (index, vector)
            })
            .collect();
        items.sort_by_key(|(i, _)| *i);
        let mut usage = body.get("usage").map(openai_chat::parse_usage).unwrap_or_default();
        // Some providers report only `total_tokens`, which for embeddings is all input.
        if usage.prompt_tokens == 0 {
            usage.prompt_tokens = usage.total_tokens;
        }
        Ok(EmbeddingOutput {
            model: body.get("model").and_then(Value::as_str).unwrap_or_default().to_string(),
            data: items.into_iter().map(|(_, v)| v).collect(),
            usage,
        })
    }

    fn build_rerank(&self, req: &RerankRequest, target: &Target) -> Result<HttpRequest, LvError> {
        let Some(style) = self.quirks.rerank else {
            return Err(LvError::new(
                ErrorKind::UnsupportedParams,
                format!("provider `{}` does not support rerank", self.id),
            ));
        };
        let mut body = json!({"model": target.model, "query": req.query, "documents": req.documents});
        match (style, req.top_n) {
            (RerankStyle::Cohere, top) => {
                if let Some(n) = top {
                    body["top_n"] = n.into();
                }
                body["return_documents"] = false.into();
            }
            (RerankStyle::Voyage, Some(n)) => body["top_k"] = n.into(),
            (RerankStyle::Voyage, None) => {}
        }
        for (k, v) in &req.extra_params {
            body[k] = v.clone();
        }
        Ok(HttpRequest { url: self.url(target, &self.quirks.rerank_path)?, headers: self.headers(target)?, body })
    }

    fn parse_rerank(&self, body: &Value, req: &RerankRequest) -> Result<RerankOutput, LvError> {
        parse_listed_rerank(&self.id, body, req)
    }
}

/// A rerank answer that lists `{index, relevance_score}` under `results` or `data`, sorted most
/// relevant first and cut to `top_n` (some providers return every document whatever was asked).
/// Tokens are read from `usage` or Cohere's `meta.billed_units`.
pub(crate) fn parse_listed_rerank(provider: &str, body: &Value, req: &RerankRequest) -> Result<RerankOutput, LvError> {
    let list = body
        .get("results")
        .or_else(|| body.get("data"))
        .and_then(Value::as_array)
        .ok_or_else(|| LvError::internal("rerank response has no `results`").with_provider(provider))?;
    let mut results: Vec<RerankResult> = list
        .iter()
        .enumerate()
        .map(|(i, r)| RerankResult {
            index: r.get("index").and_then(Value::as_u64).unwrap_or(i as u64) as u32,
            relevance_score: r.get("relevance_score").or_else(|| r.get("score")).and_then(Value::as_f64).unwrap_or(0.0),
        })
        .collect();
    results.sort_by(|a, b| b.relevance_score.total_cmp(&a.relevance_score));
    if let Some(n) = req.top_n {
        results.truncate(n as usize);
    }
    let tokens = [
        body.pointer("/usage/prompt_tokens"),
        body.pointer("/usage/total_tokens"),
        body.pointer("/meta/billed_units/input_tokens"),
    ]
    .into_iter()
    .flatten()
    .find_map(Value::as_u64)
    .filter(|n| *n > 0);
    Ok(RerankOutput {
        id: body.get("id").and_then(Value::as_str).unwrap_or_default().to_string(),
        results,
        search_units: body.pointer("/meta/billed_units/search_units").and_then(Value::as_u64),
        input_tokens: tokens,
    })
}

struct OpenAiStreamParser {
    provider: String,
    inner: ChunkParser,
}

impl StreamParser for OpenAiStreamParser {
    fn parse(&mut self, event: &SseEvent) -> Result<Option<Vec<OutputDelta>>, LvError> {
        let data = event.data.trim();
        if data == "[DONE]" {
            return Ok(None);
        }
        if data.is_empty() {
            return Ok(Some(vec![]));
        }
        let chunk: Value = serde_json::from_str(data).map_err(|e| {
            LvError::new(ErrorKind::ApiConnection, format!("malformed stream chunk: {e}")).with_provider(&self.provider)
        })?;
        if let Some(err) = chunk.get("error") {
            // Some compatible providers report failures mid-stream as an `error` object.
            let status = err.get("code").and_then(Value::as_u64).map(|c| c as u16).unwrap_or(500);
            return Err(errors::from_openai_style(&self.provider, status, None, &chunk.to_string()));
        }
        Ok(Some(self.inner.parse(&chunk)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lv_types::wire::openai_chat::decode_request;

    fn target() -> Target {
        Target {
            provider: "openai".into(),
            model: "gpt-4o".into(),
            api_key: Some(crate::Secret::new("sk-test")),
            ..Default::default()
        }
    }

    #[test]
    fn builds_openai_request() {
        let a = OpenAiAdapter::openai();
        let conv =
            decode_request(json!({"model": "alias", "messages": [{"role": "user", "content": "hi"}], "max_tokens": 5}))
                .unwrap();
        let req = a.build_chat(&conv, &target(), &mut TransformReport::default()).unwrap();
        assert_eq!(req.url, "https://api.openai.com/v1/chat/completions");
        assert!(req.headers.contains(&("authorization".into(), "Bearer sk-test".into())));
        assert_eq!(req.body["model"], "gpt-4o");
        assert_eq!(req.body["max_completion_tokens"], 5);
        assert!(req.body.get("max_tokens").is_none());
    }

    #[test]
    fn compat_provider_uses_custom_base_and_max_tokens() {
        let a =
            OpenAiAdapter::new("groq", Some("https://api.groq.com/openai/v1/".into()), None, OpenAiQuirks::default());
        let conv =
            decode_request(json!({"model": "x", "messages": [{"role": "user", "content": "hi"}], "max_tokens": 5}))
                .unwrap();
        let req = a.build_chat(&conv, &target(), &mut TransformReport::default()).unwrap();
        assert_eq!(req.url, "https://api.groq.com/openai/v1/chat/completions");
        assert_eq!(req.body["max_tokens"], 5);
    }

    #[test]
    fn missing_key_is_an_authentication_error_unless_optional() {
        let a = OpenAiAdapter::new(
            "p",
            Some("http://x".into()),
            Some("LV_TEST_UNSET_KEY_VAR".into()),
            OpenAiQuirks::default(),
        );
        let t = Target { model: "m".into(), ..Default::default() };
        let conv = decode_request(json!({"model": "x", "messages": [{"role": "user", "content": "hi"}]})).unwrap();
        let err = a.build_chat(&conv, &t, &mut TransformReport::default()).unwrap_err();
        assert_eq!(err.kind, ErrorKind::Authentication);
        assert!(err.message.contains("LV_TEST_UNSET_KEY_VAR"));
        let local = OpenAiAdapter::new("vllm", None, None, OpenAiQuirks { auth_required: false, ..Default::default() });
        let t = Target { model: "m".into(), api_base: Some("http://localhost:8000/v1".into()), ..Default::default() };
        let req = local.build_chat(&conv, &t, &mut TransformReport::default()).unwrap();
        assert!(!req.headers.iter().any(|(k, _)| k == "authorization"));
        let err = local.build_chat(&conv, &Target::default(), &mut TransformReport::default()).unwrap_err();
        assert!(err.message.contains("api_base"));
    }

    #[test]
    fn azure_uses_deployment_urls_and_api_key_header() {
        let a = OpenAiAdapter::azure();
        let t = Target {
            provider: "azure".into(),
            model: "gpt4o-prod".into(),
            api_base: Some("https://res.openai.azure.com/".into()),
            api_key: Some(crate::Secret::new("az-key")),
            ..Default::default()
        };
        let conv = decode_request(json!({"model": "x", "messages": [{"role": "user", "content": "hi"}]})).unwrap();
        let req = a.build_chat(&conv, &t, &mut TransformReport::default()).unwrap();
        assert_eq!(
            req.url,
            "https://res.openai.azure.com/openai/deployments/gpt4o-prod/chat/completions?api-version=2024-10-21"
        );
        assert!(req.headers.contains(&("api-key".into(), "az-key".into())));
        assert!(!req.headers.iter().any(|(k, _)| k == "authorization"));
        let t2 = Target { api_version: Some("2025-01-01-preview".into()), ..t };
        let emb = a
            .build_embedding(&EmbeddingRequest::from_openai(json!({"model": "e", "input": "x"})).unwrap(), &t2)
            .unwrap();
        assert!(emb.url.ends_with("/openai/deployments/gpt4o-prod/embeddings?api-version=2025-01-01-preview"));
        // A path's own query joins the version.
        assert_eq!(
            a.url(&t2, "videos/v1/content?variant=thumbnail").unwrap(),
            "https://res.openai.azure.com/openai/deployments/gpt4o-prod/videos/v1/content?api-version=2025-01-01-preview&variant=thumbnail"
        );
        let err = a
            .build_chat(&conv, &Target { model: "d".into(), ..Default::default() }, &mut TransformReport::default())
            .unwrap_err();
        assert!(err.message.contains("api_base"));
    }

    #[test]
    fn custom_auth_header_query_and_templated_base() {
        let a = OpenAiAdapter::new(
            "azure_ai",
            Some("https://api.example.com/accounts/${ACCOUNT_ID}/v1".into()),
            None,
            OpenAiQuirks {
                auth_header: "api-key".into(),
                query: Some("api-version=2024-05-01-preview".into()),
                ..Default::default()
            },
        );
        let mut t = Target { model: "m".into(), api_key: Some(crate::Secret::new("k")), ..Default::default() };
        t.credentials.insert("account_id".into(), crate::Secret::new("acc1"));
        let conv = decode_request(json!({"model": "x", "messages": [{"role": "user", "content": "hi"}]})).unwrap();
        let req = a.build_chat(&conv, &t, &mut TransformReport::default()).unwrap();
        assert_eq!(req.url, "https://api.example.com/accounts/acc1/v1/chat/completions?api-version=2024-05-01-preview");
        assert!(req.headers.contains(&("api-key".into(), "k".into())));
        t.credentials.clear();
        if std::env::var("ACCOUNT_ID").is_err() {
            let err = a.build_chat(&conv, &t, &mut TransformReport::default()).unwrap_err();
            assert!(err.message.contains("credentials.account_id"));
        }
    }

    #[test]
    fn stream_parser_handles_done_and_error_chunks() {
        let mut p = OpenAiAdapter::openai().stream_parser(&Target::default());
        let ev = |d: &str| SseEvent { data: d.into(), ..Default::default() };
        let first = p
            .parse(&ev(r#"{"id":"1","model":"m","created":1,"choices":[{"index":0,"delta":{"content":"hi"}}]}"#))
            .unwrap()
            .unwrap();
        assert_eq!(first.len(), 2);
        assert!(p.parse(&ev("[DONE]")).unwrap().is_none());
        let err = p.parse(&ev(r#"{"error":{"message":"overloaded","code":503}}"#)).unwrap_err();
        assert_eq!(err.kind, ErrorKind::ServiceUnavailable);
    }

    #[test]
    fn embeddings_round_trip() {
        let a = OpenAiAdapter::openai();
        let req = EmbeddingRequest::from_openai(json!({"model": "e", "input": ["a", "b"], "dimensions": 8})).unwrap();
        let t = Target { model: "text-embedding-3-small".into(), ..target() };
        let http = a.build_embedding(&req, &t).unwrap();
        assert_eq!(http.url, "https://api.openai.com/v1/embeddings");
        assert_eq!(http.body, json!({"model": "text-embedding-3-small", "input": ["a", "b"], "dimensions": 8}));
        let out = a
            .parse_embedding(
                &json!({"model": "m", "data": [{"index": 1, "embedding": [0.5]}, {"index": 0, "embedding": [0.25]}],
                        "usage": {"prompt_tokens": 2, "total_tokens": 2}}),
                &t,
            )
            .unwrap();
        assert_eq!(out.data, vec![EmbeddingVector::Float(vec![0.25]), EmbeddingVector::Float(vec![0.5])]);
        assert_eq!(out.usage.prompt_tokens, 2);
    }
}
