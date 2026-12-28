//! SAP generative AI hub (SAP AI Core), through a deployment's OpenAI-compatible API at
//! `<AI_API_URL>/v2/inference/deployments/<deployment id>/chat/completions`. The deployment's
//! `model` is the AI Core deployment id.
//!
//! The AI API address comes from the service key (`serviceurls.AI_API_URL`), else `api_base` or
//! `AICORE_BASE_URL`. Sign-in is OAuth client credentials from the service key — see
//! [`crate::oauth::SapOAuth`]. The resource group is `sap_resource_group` (or
//! `AICORE_RESOURCE_GROUP`), `default` when unset.

use lv_types::{ErrorKind, LvError};

use crate::{
    Target,
    auth::CredentialSource,
    oauth::SapOAuth,
    openai::{OpenAiAdapter, OpenAiQuirks},
    openai_family::{Family, OpenAiFamilyAdapter, with_key},
};

const DEFAULT_API_VERSION: &str = "2024-10-21";

#[derive(Debug, Default)]
pub struct Sap {
    oauth: SapOAuth,
}

pub type SapAdapter = OpenAiFamilyAdapter<Sap>;

impl Default for SapAdapter {
    fn default() -> Self {
        OpenAiFamilyAdapter(Sap::default())
    }
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

impl Family for Sap {
    fn id(&self) -> &'static str {
        "sap"
    }

    fn source(&self) -> &dyn CredentialSource {
        &self.oauth
    }

    fn resolve(&self, target: &Target) -> Result<(OpenAiAdapter, Target), LvError> {
        let api = target
            .credential("sap_api_url")
            .or_else(|| target.api_base.clone().filter(|b| !b.is_empty()))
            .or_else(|| env("AICORE_BASE_URL"))
            .ok_or_else(|| {
                LvError::bad_request(
                    "sap needs the AI API address: a service key with serviceurls.AI_API_URL, `api_base` or AICORE_BASE_URL",
                )
                .with_provider("sap")
            })?;
        let api = api.trim_end_matches('/');
        let api = api.strip_suffix("/v2").unwrap_or(api);
        let token = target.credential("access_token").ok_or_else(|| {
            LvError::new(
                ErrorKind::Authentication,
                "no SAP AI Core credentials: set sap_service_key (or AICORE_SERVICE_KEY), or sap_client_id, sap_client_secret and sap_auth_url",
            )
            .with_provider("sap")
        })?;
        let deployment = crate::sigv4::uri_encode(&target.model, true);
        let mut t = with_key(target, format!("{api}/v2/inference/deployments/{deployment}"), token);
        let group = target
            .credential("sap_resource_group")
            .or_else(|| env("AICORE_RESOURCE_GROUP"))
            .unwrap_or_else(|| "default".into());
        t.headers.entry("ai-resource-group".into()).or_insert(group);
        let version = target.api_version.as_deref().unwrap_or(DEFAULT_API_VERSION);
        let quirks = OpenAiQuirks { query: Some(format!("api-version={version}")), ..Default::default() };
        Ok((OpenAiAdapter::new("sap", None, None, quirks), t))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ProviderAdapter, Secret};
    use lv_types::{TransformReport, wire::openai_chat::decode_request};
    use serde_json::json;

    #[test]
    fn calls_the_deployment_in_the_resource_group() {
        let a = SapAdapter::default();
        let conv = decode_request(json!({"model": "x", "messages": [{"role": "user", "content": "hi"}]})).unwrap();
        let mut t = Target { provider: "sap".into(), model: "d1234abcd".into(), ..Default::default() };
        t.credentials.insert("access_token".into(), Secret::new("tok"));
        t.credentials.insert("sap_api_url".into(), Secret::new("https://api.ai.eu10.ml.hana.ondemand.com/v2/"));
        t.credentials.insert("sap_resource_group".into(), Secret::new("team-a"));
        let req = a.build_chat(&conv, &t, &mut TransformReport::default()).unwrap();
        assert_eq!(
            req.url,
            "https://api.ai.eu10.ml.hana.ondemand.com/v2/inference/deployments/d1234abcd/chat/completions?api-version=2024-10-21"
        );
        assert!(req.headers.contains(&("authorization".into(), "Bearer tok".into())));
        assert!(req.headers.contains(&("ai-resource-group".into(), "team-a".into())));
    }

    #[test]
    fn needs_a_token() {
        let a = SapAdapter::default();
        let conv = decode_request(json!({"model": "x", "messages": [{"role": "user", "content": "hi"}]})).unwrap();
        let t = Target {
            provider: "sap".into(),
            model: "d".into(),
            api_base: Some("https://x".into()),
            ..Default::default()
        };
        let err = a.build_chat(&conv, &t, &mut TransformReport::default()).unwrap_err();
        assert_eq!(err.kind, ErrorKind::Authentication);
    }
}
