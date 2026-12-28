//! Provider adapters (ARCHITECTURE.md §5.3).
//!
//! An adapter turns the IR into a provider HTTP request and the provider's response back into
//! the IR. It does no I/O itself: [`exec`] performs the call, applies timeouts and normalises
//! streams, so every adapter gets identical transport behaviour.

pub mod anthropic;
pub mod assemblyai;
pub mod auth;
pub mod batches;
pub mod bedrock;
mod bedrock_images;
mod bedrock_retrieval;
pub mod bfl;
pub mod cohere;
pub mod databricks;
pub mod deepgram;
pub mod elevenlabs;
pub mod errors;
pub mod exec;
pub mod fal;
pub mod gemini;
mod google_media;
pub mod media;
pub mod oauth;
pub mod oci;
pub mod ollama;
pub mod openai;
pub(crate) mod openai_family;
pub mod polly;
mod registry;
pub mod replicate;
pub mod runway;
pub mod sagemaker;
pub mod sap;
pub mod sigv4;
pub mod snowflake;
pub mod soniox;
pub mod stability;
pub mod vertex;
pub mod watsonx;

/// For reading the AWS event streams that Bedrock answers streamed calls with.
pub use lv_http::{EventStreamDecoder, EventStreamMessage};

use std::{collections::BTreeMap, fmt, future::Future, pin::Pin, sync::Arc, time::Duration};

use lv_http::SseEvent;
use lv_types::{
    Conversation, EmbeddingOutput, EmbeddingRequest, ErrorKind, LvError, ModelOutput, OutputDelta, RerankOutput,
    RerankRequest, TransformReport,
};
use serde_json::Value;

pub use registry::{CompatProviderSpec, ProviderRegistry, builtin_compat_specs, native_ids};
pub mod reference;

/// A secret that never appears in `Debug` output or logs.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(***)")
    }
}

/// Reads `${secret:...}` references in a target's `api_key`, `credentials` and `headers` each time
/// it is used, so a secret changed in its secret manager reaches calls without a restart. What
/// implements it decides how long a value is kept.
pub trait SecretLookup: Send + Sync + fmt::Debug {
    /// `text` with each reference replaced by the secret's value.
    fn expand<'a>(&'a self, text: &'a str) -> Pin<Box<dyn Future<Output = Result<String, LvError>> + Send + 'a>>;
}

/// Where and how to call one concrete deployment.
#[derive(Debug, Clone, Default)]
pub struct Target {
    pub provider: String,
    /// Model name as the provider knows it.
    pub model: String,
    pub api_base: Option<String>,
    pub api_key: Option<Secret>,
    pub api_version: Option<String>,
    /// Extra headers sent with every request.
    pub headers: BTreeMap<String, String>,
    /// Total time allowed for a non-streaming call.
    pub timeout: Option<Duration>,
    /// Time allowed until the first streamed event, and between events.
    pub stream_timeout: Option<Duration>,
    /// Cloud region (AWS Bedrock, Vertex AI).
    pub region: Option<String>,
    /// Provider-specific credentials, e.g. `aws_access_key_id`, `aws_secret_access_key`,
    /// `aws_session_token`.
    pub credentials: BTreeMap<String, Secret>,
    /// Reads secret manager references in the fields above, when there are any.
    pub secrets: Option<Arc<dyn SecretLookup>>,
}

impl Target {
    /// Whether any credential is still a secret manager reference.
    pub fn has_secret_references(&self) -> bool {
        let refers = |s: &str| s.contains("${secret:");
        self.api_key.as_ref().is_some_and(|k| refers(k.expose()))
            || self.credentials.values().any(|v| refers(v.expose()))
            || self.headers.values().any(|v| refers(v))
    }

    pub fn credential(&self, name: &str) -> Option<String> {
        self.credentials.get(name).map(|s| s.expose().to_string())
    }
}

/// A fully-built upstream request. Bodies are JSON for every adapter so far; the executor sends
/// exactly `serde_json::to_vec(&body)`, which request signers rely on.
#[derive(Debug, Clone)]
pub struct HttpRequest {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Value,
}

/// A client-facing API family that some providers serve natively.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeApi {
    OpenAi,
    Anthropic,
}

/// Wire framing of a provider's streaming responses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamFormat {
    /// Server-sent events.
    Sse,
    /// AWS `vnd.amazon.eventstream`; events reach the parser as `SseEvent { event: :event-type,
    /// data: payload }`, exceptions as `event: "exception:<type>"`.
    AwsEventStream,
    /// One JSON object per line; each line reaches the parser as `SseEvent { data: line }`.
    NdJson,
}

/// Converts provider stream events into deltas. `Ok(None)` signals the end of the stream.
pub trait StreamParser: Send {
    fn parse(&mut self, event: &SseEvent) -> Result<Option<Vec<OutputDelta>>, LvError>;
}

pub trait ProviderAdapter: Send + Sync {
    fn id(&self) -> &str;

    fn build_chat(
        &self,
        conv: &Conversation,
        target: &Target,
        report: &mut TransformReport,
    ) -> Result<HttpRequest, LvError>;

    fn parse_chat(&self, body: &Value, target: &Target) -> Result<ModelOutput, LvError>;

    fn stream_parser(&self, _target: &Target) -> Box<dyn StreamParser>;

    fn stream_format(&self, _target: &Target) -> StreamFormat {
        StreamFormat::Sse
    }

    /// For asynchronous APIs: the URL to poll (GET) while `body` describes an unfinished job.
    fn poll_url(&self, _body: &Value) -> Option<String> {
        None
    }

    /// Streaming takes two requests: the call creates a job whose response names a stream URL.
    fn two_step_stream(&self) -> bool {
        false
    }

    fn stream_url(&self, _body: &Value) -> Option<String> {
        None
    }

    /// Whether this provider's default address is on the public internet. If not, a request with
    /// no `api_base` reaches a service on the gateway's own machine or network.
    fn default_address_is_public(&self) -> bool {
        true
    }

    /// Whether a request needs credentials. A provider that does reads them from the deployment and,
    /// failing that, from the gateway's own environment, files or cloud role; one that does not (a
    /// local server) calls without any.
    fn requires_credentials(&self) -> bool {
        true
    }

    /// Credentials that must be fetched at request time (OAuth tokens, assumed roles).
    fn credential_source(&self) -> Option<&dyn auth::CredentialSource> {
        None
    }

    /// Whether this provider serves `path` of `api` natively, so a request in that format can be
    /// forwarded unchanged instead of translated.
    fn supports_native(&self, _api: NativeApi, _path: &str) -> bool {
        false
    }

    /// URL and auth headers for an Anthropic-format endpoint (`messages`,
    /// `messages/count_tokens`) forwarded with only the model rewritten.
    fn anthropic_endpoint(&self, _target: &Target, path: &str) -> Result<(String, Vec<(String, String)>), LvError> {
        Err(LvError::new(
            ErrorKind::UnsupportedParams,
            format!("provider `{}` does not serve Anthropic `/v1/{path}`", self.id()),
        ))
    }

    /// An image or audio request in OpenAI's shape (`images/generations`, `audio/speech`,
    /// `audio/transcriptions`) as calls to this provider's own API, for providers that do not
    /// serve OpenAI's. `None` forwards the request through [`Self::openai_endpoint`] instead.
    fn media(
        &self,
        _path: &str,
        _body: &exec::ForwardBody,
        _target: &Target,
    ) -> Option<Result<media::MediaFlow, LvError>> {
        None
    }

    /// URL and auth headers for an OpenAI-format endpoint (`completions`, `images/generations`,
    /// `audio/speech`, …) that is forwarded with only the model name rewritten. Only providers
    /// that serve the OpenAI API natively implement this.
    fn openai_endpoint(&self, _target: &Target, path: &str) -> Result<(String, Vec<(String, String)>), LvError> {
        Err(LvError::new(
            ErrorKind::UnsupportedParams,
            format!("provider `{}` does not support `/v1/{path}`", self.id()),
        ))
    }

    /// Where a request to this provider's own API goes, and the headers that let it in, for a
    /// request passed through as the caller sent it. `path` is under the API's root, as sent
    /// (percent-encoded, with its query), and `body` is signed where the provider signs requests.
    /// The headers are credentials and the deployment's own headers; never a content type.
    fn pass_through(
        &self,
        _target: &Target,
        _method: &str,
        _path: &str,
        _body: &[u8],
    ) -> Result<(String, Vec<(String, String)>), LvError> {
        Err(LvError::new(ErrorKind::UnsupportedParams, format!("provider `{}` cannot be passed through", self.id())))
    }

    /// The WebSocket address of this provider's Realtime API for the deployment's model, and the
    /// headers that let a connection in. `query` is the caller's own query, without `model`.
    fn realtime_endpoint(&self, _target: &Target, _query: &str) -> Result<(String, Vec<(String, String)>), LvError> {
        Err(LvError::new(
            ErrorKind::UnsupportedParams,
            format!("provider `{}` has no Realtime API; use an OpenAI or Azure OpenAI deployment", self.id()),
        ))
    }

    /// Classifies a non-2xx upstream response.
    fn classify_error(&self, status: u16, retry_after: Option<Duration>, body: &str) -> LvError;

    /// The most inputs one embedding call may carry. A request with more is split into calls of at
    /// most this many, whose answers are joined in order. `None` sends every request whole.
    fn embedding_batch_limit(&self, _target: &Target) -> Option<usize> {
        None
    }

    fn build_embedding(&self, _req: &EmbeddingRequest, _target: &Target) -> Result<HttpRequest, LvError> {
        Err(LvError::new(ErrorKind::UnsupportedParams, format!("provider `{}` does not support embeddings", self.id())))
    }

    fn parse_embedding(&self, _body: &Value, _target: &Target) -> Result<EmbeddingOutput, LvError> {
        Err(LvError::new(ErrorKind::UnsupportedParams, format!("provider `{}` does not support embeddings", self.id())))
    }

    fn build_rerank(&self, _req: &RerankRequest, _target: &Target) -> Result<HttpRequest, LvError> {
        Err(LvError::new(ErrorKind::UnsupportedParams, format!("provider `{}` does not support rerank", self.id())))
    }

    fn parse_rerank(&self, _body: &Value, _req: &RerankRequest) -> Result<RerankOutput, LvError> {
        Err(LvError::new(ErrorKind::UnsupportedParams, format!("provider `{}` does not support rerank", self.id())))
    }
}

/// Resolves the API key: explicit deployment key first, then the provider's environment variable.
pub(crate) fn resolve_api_key(target: &Target, env_var: Option<&str>) -> Option<String> {
    target
        .api_key
        .as_ref()
        .map(|k| k.expose().to_string())
        .or_else(|| env_var.and_then(|v| std::env::var(v).ok()).filter(|k| !k.is_empty()))
}

pub(crate) fn join_url(base: &str, path: &str) -> String {
    format!("{}/{}", base.trim_end_matches('/'), path.trim_start_matches('/'))
}

/// An adapter's headers less the content type, which a passed-through request keeps as sent.
pub(crate) fn without_content_type(headers: Vec<(String, String)>) -> Vec<(String, String)> {
    headers.into_iter().filter(|(k, _)| !k.eq_ignore_ascii_case("content-type")).collect()
}
