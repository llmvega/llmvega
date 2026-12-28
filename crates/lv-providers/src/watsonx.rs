//! IBM watsonx.ai chat (`/ml/v1/text/chat`, streaming `/ml/v1/text/chat_stream`) and embeddings
//! (`/ml/v1/text/embeddings`).
//!
//! The request is the OpenAI chat format with `model_id` for `model` and the watsonx project
//! (`watsonx_project_id` or `WATSONX_PROJECT_ID`) or deployment space (`watsonx_space_id` or
//! `WATSONX_SPACE_ID`). The address is `api_base`, `WATSONX_URL`, or the IBM Cloud region's
//! (`https://<region>.ml.cloud.ibm.com`). Sign-in is an IAM token from an IBM Cloud API key — see
//! [`crate::oauth::IbmIam`].

use std::time::Duration;

use lv_types::{
    Conversation, EmbeddingInput, EmbeddingOutput, EmbeddingRequest, EmbeddingVector, ErrorKind, LvError, ModelOutput,
    TransformReport, Usage,
    wire::openai_chat::{self, EncodeOptions},
};
use serde_json::{Value, json};

use crate::{
    HttpRequest, ProviderAdapter, StreamParser, Target, errors,
    oauth::IbmIam,
    openai::{OpenAiAdapter, OpenAiQuirks},
};

const DEFAULT_VERSION: &str = "2024-05-31";

#[derive(Debug, Default)]
pub struct WatsonxAdapter {
    iam: IbmIam,
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn base(target: &Target) -> Result<String, LvError> {
    let base = target
        .api_base
        .clone()
        .filter(|b| !b.is_empty())
        .or_else(|| env("WATSONX_URL"))
        .or_else(|| target.region.as_ref().map(|r| format!("https://{r}.ml.cloud.ibm.com")))
        .ok_or_else(|| {
            LvError::bad_request(
                "watsonx needs `api_base` (e.g. https://us-south.ml.cloud.ibm.com), WATSONX_URL or `region`",
            )
            .with_provider("watsonx")
        })?;
    Ok(base.trim_end_matches('/').to_string())
}

/// `project_id` or `space_id`, whichever the deployment names.
fn scope(target: &Target) -> Result<(&'static str, String), LvError> {
    if let Some(p) = target.credential("watsonx_project_id").or_else(|| env("WATSONX_PROJECT_ID")) {
        return Ok(("project_id", p));
    }
    if let Some(s) = target.credential("watsonx_space_id").or_else(|| env("WATSONX_SPACE_ID")) {
        return Ok(("space_id", s));
    }
    Err(LvError::bad_request(
        "watsonx needs watsonx_project_id or watsonx_space_id (or WATSONX_PROJECT_ID / WATSONX_SPACE_ID)",
    )
    .with_provider("watsonx"))
}

fn headers(target: &Target) -> Result<Vec<(String, String)>, LvError> {
    let token = target.credential("access_token").ok_or_else(|| {
        LvError::new(
            ErrorKind::Authentication,
            "no watsonx credentials: set `api_key` (an IBM Cloud API key) or WATSONX_APIKEY",
        )
        .with_provider("watsonx")
    })?;
    let mut h = vec![
        ("content-type".to_string(), "application/json".to_string()),
        ("accept".to_string(), "application/json".to_string()),
        ("authorization".to_string(), format!("Bearer {token}")),
    ];
    h.extend(target.headers.iter().map(|(k, v)| (k.to_lowercase(), v.clone())));
    Ok(h)
}

fn url(target: &Target, path: &str) -> Result<String, LvError> {
    let version = target.api_version.as_deref().unwrap_or(DEFAULT_VERSION);
    Ok(format!("{}/ml/v1/{path}?version={version}", base(target)?))
}

impl ProviderAdapter for WatsonxAdapter {
    fn id(&self) -> &str {
        "watsonx"
    }

    fn credential_source(&self) -> Option<&dyn crate::auth::CredentialSource> {
        Some(&self.iam)
    }

    fn build_chat(
        &self,
        conv: &Conversation,
        target: &Target,
        report: &mut TransformReport,
    ) -> Result<HttpRequest, LvError> {
        let opts = EncodeOptions {
            provider: "watsonx",
            model: &target.model,
            passthrough_extra_params: true,
            use_max_completion_tokens: false,
            supports_top_k: false,
        };
        let mut body = openai_chat::encode_request(conv, &opts, report);
        let (key, id) = scope(target)?;
        if let Some(obj) = body.as_object_mut() {
            if let Some(model) = obj.remove("model") {
                obj.insert("model_id".into(), model);
            }
            // The streaming endpoint is a separate path; neither takes these fields.
            obj.remove("stream");
            obj.remove("stream_options");
            obj.insert(key.into(), id.into());
        }
        let path = if conv.stream { "text/chat_stream" } else { "text/chat" };
        Ok(HttpRequest { url: url(target, path)?, headers: headers(target)?, body })
    }

    fn parse_chat(&self, body: &Value, target: &Target) -> Result<ModelOutput, LvError> {
        let mut body = body.clone();
        if body.get("model").is_none()
            && let Some(m) = body.get("model_id").cloned()
        {
            body["model"] = m;
        }
        let mut out = openai_chat::parse_response(&body).map_err(|e| e.with_provider("watsonx"))?;
        if out.model.is_empty() {
            out.model = target.model.clone();
        }
        Ok(out)
    }

    fn stream_parser(&self, target: &Target) -> Box<dyn StreamParser> {
        // Each event's data is an OpenAI-style chunk, with `model_id` in place of `model`.
        OpenAiAdapter::new("watsonx", None, None, OpenAiQuirks::default()).stream_parser(target)
    }

    fn classify_error(&self, status: u16, retry_after: Option<Duration>, body: &str) -> LvError {
        // `{"errors": [{"code", "message"}], "status_code"}`: lift the first message to where the
        // OpenAI-style reader looks.
        let lifted = serde_json::from_str::<Value>(body).ok().and_then(|v| {
            let first = v.pointer("/errors/0")?;
            Some(json!({"error": {"message": first.get("message")?, "code": first.get("code")}}).to_string())
        });
        errors::from_openai_style("watsonx", status, retry_after, lifted.as_deref().unwrap_or(body))
    }

    fn build_embedding(&self, req: &EmbeddingRequest, target: &Target) -> Result<HttpRequest, LvError> {
        let inputs = req
            .inputs
            .iter()
            .map(|i| match i {
                EmbeddingInput::Text(t) => Ok(json!(t)),
                EmbeddingInput::Tokens(_) => {
                    Err(LvError::new(ErrorKind::UnsupportedParams, "watsonx embeds text only, not token arrays")
                        .with_provider("watsonx"))
                }
            })
            .collect::<Result<Vec<_>, _>>()?;
        if req.dimensions.is_some() {
            return Err(LvError::new(ErrorKind::UnsupportedParams, "watsonx embeddings do not take `dimensions`")
                .with_provider("watsonx"));
        }
        let (key, id) = scope(target)?;
        let body = json!({"inputs": inputs, "model_id": target.model, key: id});
        Ok(HttpRequest { url: url(target, "text/embeddings")?, headers: headers(target)?, body })
    }

    fn parse_embedding(&self, body: &Value, target: &Target) -> Result<EmbeddingOutput, LvError> {
        let results = body
            .get("results")
            .and_then(Value::as_array)
            .ok_or_else(|| LvError::internal("watsonx embedding response has no `results`").with_provider("watsonx"))?;
        let tokens = body.get("input_token_count").and_then(Value::as_u64).unwrap_or(0);
        Ok(EmbeddingOutput {
            model: body.get("model_id").and_then(Value::as_str).unwrap_or(&target.model).to_string(),
            data: results
                .iter()
                .map(|r| {
                    let v = r.get("embedding").unwrap_or(r);
                    EmbeddingVector::Float(
                        v.as_array().into_iter().flatten().filter_map(Value::as_f64).map(|f| f as f32).collect(),
                    )
                })
                .collect(),
            usage: Usage { prompt_tokens: tokens, total_tokens: tokens, ..Default::default() },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Secret;
    use lv_types::wire::openai_chat::decode_request;

    fn target() -> Target {
        let mut t = Target {
            provider: "watsonx".into(),
            model: "ibm/granite-3-8b-instruct".into(),
            region: Some("eu-de".into()),
            ..Default::default()
        };
        t.credentials.insert("access_token".into(), Secret::new("iam-tok"));
        t.credentials.insert("watsonx_project_id".into(), Secret::new("proj-1"));
        t
    }

    #[test]
    fn chat_carries_model_id_and_project() {
        let a = WatsonxAdapter::default();
        let conv =
            decode_request(json!({"model": "x", "messages": [{"role": "user", "content": "hi"}], "stream": true}))
                .unwrap();
        let req = a.build_chat(&conv, &target(), &mut TransformReport::default()).unwrap();
        assert_eq!(req.url, "https://eu-de.ml.cloud.ibm.com/ml/v1/text/chat_stream?version=2024-05-31");
        assert_eq!(req.body["model_id"], "ibm/granite-3-8b-instruct");
        assert_eq!(req.body["project_id"], "proj-1");
        assert!(req.body.get("model").is_none() && req.body.get("stream").is_none());
        assert!(req.headers.contains(&("authorization".into(), "Bearer iam-tok".into())));
    }

    #[test]
    fn parses_chat_and_embeddings() {
        let a = WatsonxAdapter::default();
        let out = a
            .parse_chat(
                &json!({"id": "c1", "model_id": "ibm/granite", "created": 1, "choices": [{"index": 0,
                    "message": {"role": "assistant", "content": "hello"}, "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": 3, "completion_tokens": 1, "total_tokens": 4}}),
                &target(),
            )
            .unwrap();
        assert_eq!(out.model, "ibm/granite");
        assert_eq!(out.usage.as_ref().unwrap().completion_tokens, 1);
        let emb = a
            .parse_embedding(
                &json!({"model_id": "ibm/slate", "results": [{"embedding": [0.5]}], "input_token_count": 2}),
                &target(),
            )
            .unwrap();
        assert_eq!(emb.data, vec![EmbeddingVector::Float(vec![0.5])]);
        assert_eq!(emb.usage.prompt_tokens, 2);
    }

    #[test]
    fn errors_are_lifted() {
        let err = WatsonxAdapter::default().classify_error(
            400,
            None,
            r#"{"errors": [{"code": "invalid_input", "message": "bad model"}], "status_code": 400}"#,
        );
        assert!(err.message.contains("bad model"));
    }
}
