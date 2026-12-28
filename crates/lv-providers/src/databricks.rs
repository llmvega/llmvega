//! Databricks Model Serving, through its OpenAI-compatible API under
//! `<workspace>/serving-endpoints`. The deployment's `model` is the serving endpoint's name.
//!
//! The workspace is the deployment's `api_base` (or `DATABRICKS_HOST`). Sign-in is a personal
//! access token (`api_key` or `DATABRICKS_TOKEN`), or OAuth for a service principal
//! (`databricks_client_id` / `databricks_client_secret`, or `DATABRICKS_CLIENT_ID` /
//! `DATABRICKS_CLIENT_SECRET`) — see [`crate::oauth::DatabricksOAuth`].

use lv_types::{ErrorKind, LvError};

use crate::{
    Target,
    auth::CredentialSource,
    oauth::{DatabricksOAuth, databricks_workspace},
    openai::{OpenAiAdapter, OpenAiQuirks},
    openai_family::{Family, OpenAiFamilyAdapter, with_key},
};

#[derive(Debug, Default)]
pub struct Databricks {
    oauth: DatabricksOAuth,
}

pub type DatabricksAdapter = OpenAiFamilyAdapter<Databricks>;

impl Default for DatabricksAdapter {
    fn default() -> Self {
        OpenAiFamilyAdapter(Databricks::default())
    }
}

impl Family for Databricks {
    fn id(&self) -> &'static str {
        "databricks"
    }

    fn source(&self) -> &dyn CredentialSource {
        &self.oauth
    }

    fn resolve(&self, target: &Target) -> Result<(OpenAiAdapter, Target), LvError> {
        let workspace = databricks_workspace(target).ok_or_else(|| {
            LvError::bad_request("databricks needs `api_base` (the workspace address) or DATABRICKS_HOST")
                .with_provider("databricks")
        })?;
        let key = target
            .credential("access_token")
            .or_else(|| crate::resolve_api_key(target, Some("DATABRICKS_TOKEN")))
            .ok_or_else(|| {
                LvError::new(
                    ErrorKind::Authentication,
                    "no Databricks credentials: set `api_key` (a personal access token), DATABRICKS_TOKEN, or a service principal's databricks_client_id and databricks_client_secret",
                )
                .with_provider("databricks")
            })?;
        let inner = OpenAiAdapter::new("databricks", None, None, OpenAiQuirks::default());
        Ok((inner, with_key(target, format!("{workspace}/serving-endpoints"), key)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ProviderAdapter, Secret};
    use lv_types::{TransformReport, wire::openai_chat::decode_request};
    use serde_json::json;

    #[test]
    fn calls_the_serving_endpoint_with_the_token() {
        let a = DatabricksAdapter::default();
        let conv = decode_request(json!({"model": "x", "messages": [{"role": "user", "content": "hi"}]})).unwrap();
        for base in ["https://adb-1.azuredatabricks.net", "https://adb-1.azuredatabricks.net/serving-endpoints/"] {
            let t = Target {
                provider: "databricks".into(),
                model: "databricks-claude-sonnet-4".into(),
                api_base: Some(base.into()),
                api_key: Some(Secret::new("dapi-test")),
                ..Default::default()
            };
            let req = a.build_chat(&conv, &t, &mut TransformReport::default()).unwrap();
            assert_eq!(req.url, "https://adb-1.azuredatabricks.net/serving-endpoints/chat/completions");
            assert!(req.headers.contains(&("authorization".into(), "Bearer dapi-test".into())));
            assert_eq!(req.body["model"], "databricks-claude-sonnet-4");
        }
    }

    #[test]
    fn a_fetched_token_is_used() {
        let a = DatabricksAdapter::default();
        let conv = decode_request(json!({"model": "x", "messages": [{"role": "user", "content": "hi"}]})).unwrap();
        let mut t = Target {
            provider: "databricks".into(),
            model: "m".into(),
            api_base: Some("https://w".into()),
            ..Default::default()
        };
        if std::env::var("DATABRICKS_TOKEN").is_err() {
            let err = a.build_chat(&conv, &t, &mut TransformReport::default()).unwrap_err();
            assert_eq!(err.kind, ErrorKind::Authentication);
        }
        t.credentials.insert("access_token".into(), Secret::new("oauth-tok"));
        let req = a.build_chat(&conv, &t, &mut TransformReport::default()).unwrap();
        assert!(req.headers.contains(&("authorization".into(), "Bearer oauth-tok".into())));
    }
}
