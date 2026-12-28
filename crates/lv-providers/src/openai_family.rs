//! Providers that speak the OpenAI chat API at an address and with credentials of their own
//! (Databricks, Snowflake Cortex, SAP AI Core). Each one works out its address, headers and
//! token in [`Family::resolve`], and the OpenAI adapter does the rest.

use std::time::Duration;

use lv_types::{
    Conversation, EmbeddingOutput, EmbeddingRequest, LvError, ModelOutput, TransformReport, wire::openai_chat,
};
use serde_json::Value;

use crate::{
    HttpRequest, NativeApi, ProviderAdapter, Secret, StreamParser, Target,
    auth::CredentialSource,
    errors,
    openai::{OpenAiAdapter, OpenAiQuirks},
};

pub trait Family: Send + Sync {
    fn id(&self) -> &'static str;

    /// Fetches the token the provider's sign-in needs, if any, into `credentials`.
    fn source(&self) -> &dyn CredentialSource;

    /// The OpenAI adapter to call through, and the target rewritten with the provider's address,
    /// key and headers.
    fn resolve(&self, target: &Target) -> Result<(OpenAiAdapter, Target), LvError>;

    /// Embeddings in a format of the provider's own; `None` uses the OpenAI format.
    fn build_embedding(&self, _req: &EmbeddingRequest, _target: &Target) -> Option<Result<HttpRequest, LvError>> {
        None
    }

    fn parse_embedding(&self, _body: &Value, _target: &Target) -> Option<Result<EmbeddingOutput, LvError>> {
        None
    }
}

pub struct OpenAiFamilyAdapter<F: Family>(pub(crate) F);

/// `target` with `base` as its address and `key` as its bearer token.
pub(crate) fn with_key(target: &Target, base: String, key: String) -> Target {
    let mut t = target.clone();
    t.api_base = Some(base.trim_end_matches('/').to_string());
    t.api_key = Some(Secret::new(key));
    t
}

impl<F: Family> ProviderAdapter for OpenAiFamilyAdapter<F> {
    fn id(&self) -> &str {
        self.0.id()
    }

    fn default_address_is_public(&self) -> bool {
        // Every one of these lives at an address the deployment names.
        false
    }

    fn credential_source(&self) -> Option<&dyn CredentialSource> {
        Some(self.0.source())
    }

    fn build_chat(
        &self,
        conv: &Conversation,
        target: &Target,
        report: &mut TransformReport,
    ) -> Result<HttpRequest, LvError> {
        let (inner, t) = self.0.resolve(target)?;
        inner.build_chat(conv, &t, report)
    }

    fn parse_chat(&self, body: &Value, _target: &Target) -> Result<ModelOutput, LvError> {
        openai_chat::parse_response(body).map_err(|e| e.with_provider(self.0.id()))
    }

    fn stream_parser(&self, target: &Target) -> Box<dyn StreamParser> {
        OpenAiAdapter::new(self.0.id(), None, None, OpenAiQuirks::default()).stream_parser(target)
    }

    fn supports_native(&self, api: NativeApi, path: &str) -> bool {
        api == NativeApi::OpenAi && path == "chat/completions"
    }

    fn openai_endpoint(&self, target: &Target, path: &str) -> Result<(String, Vec<(String, String)>), LvError> {
        let (inner, t) = self.0.resolve(target)?;
        inner.openai_endpoint(&t, path)
    }

    fn classify_error(&self, status: u16, retry_after: Option<Duration>, body: &str) -> LvError {
        errors::from_openai_style(self.0.id(), status, retry_after, body)
    }

    fn build_embedding(&self, req: &EmbeddingRequest, target: &Target) -> Result<HttpRequest, LvError> {
        if let Some(r) = self.0.build_embedding(req, target) {
            return r;
        }
        let (inner, t) = self.0.resolve(target)?;
        inner.build_embedding(req, &t)
    }

    fn parse_embedding(&self, body: &Value, target: &Target) -> Result<EmbeddingOutput, LvError> {
        if let Some(r) = self.0.parse_embedding(body, target) {
            return r;
        }
        let (inner, t) = self.0.resolve(target)?;
        inner.parse_embedding(body, &t)
    }
}
