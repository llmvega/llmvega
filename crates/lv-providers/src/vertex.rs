//! Google Vertex AI: Gemini models (`publishers/google`), Anthropic Claude models
//! (`publishers/anthropic`, `rawPredict`) and text embeddings (`predict`).
//!
//! Auth is a Google OAuth access token from [`GoogleCredentials`]. Project comes from
//! `credentials.vertex_project`, `VERTEX_PROJECT` / `GOOGLE_CLOUD_PROJECT`, or the service
//! account's `project_id`; location from `region`, `VERTEX_LOCATION`, else `us-central1`.

use std::time::Duration;

use lv_types::{
    Conversation, EmbeddingInput, EmbeddingOutput, EmbeddingRequest, EmbeddingVector, ErrorKind, LvError, ModelOutput,
    RerankOutput, RerankRequest, RerankResult, TransformReport, Usage,
};
use serde_json::{Value, json};

use crate::{
    HttpRequest, ProviderAdapter, StreamParser, Target, anthropic,
    auth::GoogleCredentials,
    errors,
    gemini::{self, GeminiStreamParser},
};

const ANTHROPIC_VERSION: &str = "vertex-2023-10-16";

#[derive(Debug, Default)]
pub struct VertexAdapter {
    google: GoogleCredentials,
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn is_anthropic(target: &Target) -> bool {
    target.model.starts_with("claude")
}

impl VertexAdapter {
    /// The deployment's location, and the address that serves it.
    pub(crate) fn base(target: &Target) -> (String, String) {
        let location = target.region.clone().or_else(|| env("VERTEX_LOCATION")).unwrap_or_else(|| "us-central1".into());
        let base = target.api_base.clone().unwrap_or_else(|| {
            if location == "global" {
                "https://aiplatform.googleapis.com".into()
            } else {
                format!("https://{location}-aiplatform.googleapis.com")
            }
        });
        (location, base)
    }

    pub(crate) fn project(target: &Target) -> Result<String, LvError> {
        target
            .credential("vertex_project")
            .or_else(|| env("VERTEX_PROJECT"))
            .or_else(|| env("GOOGLE_CLOUD_PROJECT"))
            .or_else(|| target.credential("vertex_project_default"))
            .ok_or_else(|| {
                LvError::bad_request("vertex_ai needs a project: credentials.vertex_project or VERTEX_PROJECT")
                    .with_provider("vertex_ai")
            })
    }

    fn url(&self, target: &Target, publisher: &str, action: &str) -> Result<String, LvError> {
        let project = Self::project(target)?;
        let (location, base) = Self::base(target);
        Ok(format!(
            "{}/v1/projects/{project}/locations/{location}/publishers/{publisher}/models/{}:{action}",
            base.trim_end_matches('/'),
            target.model
        ))
    }

    fn headers(&self, target: &Target) -> Result<Vec<(String, String)>, LvError> {
        let token = target.credential("access_token").ok_or_else(|| {
            LvError::new(ErrorKind::Authentication, "no Google access token for vertex_ai").with_provider("vertex_ai")
        })?;
        let mut h = vec![
            ("content-type".to_string(), "application/json".to_string()),
            ("authorization".to_string(), format!("Bearer {token}")),
        ];
        h.extend(target.headers.iter().map(|(k, v)| (k.to_lowercase(), v.clone())));
        Ok(h)
    }
}

impl ProviderAdapter for VertexAdapter {
    fn id(&self) -> &str {
        "vertex_ai"
    }

    fn pass_through(
        &self,
        target: &Target,
        _method: &str,
        path: &str,
        _body: &[u8],
    ) -> Result<(String, Vec<(String, String)>), LvError> {
        let (_, base) = Self::base(target);
        Ok((crate::join_url(&base, path), crate::without_content_type(self.headers(target)?)))
    }

    fn credential_source(&self) -> Option<&dyn crate::auth::CredentialSource> {
        Some(&self.google)
    }

    fn build_chat(
        &self,
        conv: &Conversation,
        target: &Target,
        report: &mut TransformReport,
    ) -> Result<HttpRequest, LvError> {
        if is_anthropic(target) {
            let mut body = anthropic::encode_request(conv, &target.model, report);
            if let Value::Object(o) = &mut body {
                o.remove("model");
                o.insert("anthropic_version".into(), ANTHROPIC_VERSION.into());
            }
            let action = if conv.stream { "streamRawPredict" } else { "rawPredict" };
            return Ok(HttpRequest {
                url: self.url(target, "anthropic", action)?,
                headers: self.headers(target)?,
                body,
            });
        }
        let action = if conv.stream { "streamGenerateContent?alt=sse" } else { "generateContent" };
        Ok(HttpRequest {
            url: self.url(target, "google", action)?,
            headers: self.headers(target)?,
            body: gemini::encode_request(conv, "vertex_ai", report),
        })
    }

    fn parse_chat(&self, body: &Value, target: &Target) -> Result<ModelOutput, LvError> {
        if is_anthropic(target) {
            anthropic::parse_response(body).map_err(|e| e.with_provider("vertex_ai"))
        } else {
            gemini::parse_response(body, &target.model, "vertex_ai")
        }
    }

    fn stream_parser(&self, target: &Target) -> Box<dyn StreamParser> {
        if is_anthropic(target) {
            anthropic::AnthropicAdapter.stream_parser(target)
        } else {
            Box::new(GeminiStreamParser::new("vertex_ai"))
        }
    }

    fn classify_error(&self, status: u16, retry_after: Option<Duration>, body: &str) -> LvError {
        errors::from_openai_style("vertex_ai", status, retry_after, body)
    }

    fn media(
        &self,
        path: &str,
        body: &crate::exec::ForwardBody,
        target: &Target,
    ) -> Option<Result<crate::media::MediaFlow, LvError>> {
        crate::media::MediaKind::of(path)?;
        let headers = match self.headers(target) {
            Ok(h) => h,
            Err(e) => return Some(Err(e)),
        };
        crate::google_media::flow(
            "vertex_ai",
            path,
            body,
            &target.model,
            |action| self.url(target, "google", action),
            headers,
        )
    }

    fn build_embedding(&self, req: &EmbeddingRequest, target: &Target) -> Result<HttpRequest, LvError> {
        let instances: Vec<Value> = req
            .inputs
            .iter()
            .map(|i| match i {
                EmbeddingInput::Text(t) => {
                    let mut inst = json!({"content": t});
                    if let Some(task) = req.extra_params.get("task_type") {
                        inst["task_type"] = task.clone();
                    }
                    Ok(inst)
                }
                EmbeddingInput::Tokens(_) => {
                    Err(LvError::bad_request("vertex_ai embeddings accept text input only").with_param("input"))
                }
            })
            .collect::<Result<_, _>>()?;
        let mut body = json!({"instances": instances});
        if let Some(d) = req.dimensions {
            body["parameters"] = json!({"outputDimensionality": d});
        }
        Ok(HttpRequest { url: self.url(target, "google", "predict")?, headers: self.headers(target)?, body })
    }

    fn parse_embedding(&self, body: &Value, target: &Target) -> Result<EmbeddingOutput, LvError> {
        let preds = body.get("predictions").and_then(Value::as_array).ok_or_else(|| {
            LvError::internal("vertex embedding response has no predictions").with_provider("vertex_ai")
        })?;
        let tokens: u64 =
            preds.iter().filter_map(|p| p.pointer("/embeddings/statistics/token_count")?.as_f64()).sum::<f64>() as u64;
        Ok(EmbeddingOutput {
            model: target.model.clone(),
            data: preds
                .iter()
                .map(|p| {
                    EmbeddingVector::Float(
                        p.pointer("/embeddings/values")
                            .and_then(Value::as_array)
                            .map(|v| v.iter().filter_map(Value::as_f64).map(|f| f as f32).collect())
                            .unwrap_or_default(),
                    )
                })
                .collect(),
            usage: Usage::new(tokens, 0),
        })
    }

    /// Google's Ranking API (`rankingConfigs/default_ranking_config:rank` on Discovery Engine, or
    /// the deployment's `api_base`), with the deployment's model (`semantic-ranker-default@latest`).
    fn build_rerank(&self, req: &RerankRequest, target: &Target) -> Result<HttpRequest, LvError> {
        let project = Self::project(target)?;
        let base = target.api_base.clone().unwrap_or_else(|| "https://discoveryengine.googleapis.com".into());
        let url = format!(
            "{}/v1/projects/{project}/locations/global/rankingConfigs/default_ranking_config:rank",
            base.trim_end_matches('/')
        );
        let records: Vec<Value> =
            req.documents.iter().enumerate().map(|(i, d)| json!({"id": i.to_string(), "content": d})).collect();
        let mut body = json!({
            "model": target.model,
            "query": req.query,
            "records": records,
            "ignoreRecordDetailsInResponse": true,
        });
        if let Some(n) = req.top_n {
            body["topN"] = n.into();
        }
        let mut headers = self.headers(target)?;
        // Bills the project when the token is a person's rather than a service account's.
        headers.push(("x-goog-user-project".into(), project));
        Ok(HttpRequest { url, headers, body })
    }

    fn parse_rerank(&self, body: &Value, _req: &RerankRequest) -> Result<RerankOutput, LvError> {
        // A request whose records all score nothing is answered without `records`.
        let records = body.get("records").and_then(Value::as_array).cloned().unwrap_or_default();
        let mut results: Vec<RerankResult> = records
            .iter()
            .filter_map(|r| {
                Some(RerankResult {
                    index: r.get("id")?.as_str()?.parse().ok()?,
                    relevance_score: r.get("score").and_then(Value::as_f64).unwrap_or(0.0),
                })
            })
            .collect();
        results.sort_by(|a, b| b.relevance_score.total_cmp(&a.relevance_score));
        Ok(RerankOutput { results, ..Default::default() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Secret;
    use lv_types::wire::openai_chat::decode_request;

    fn target(model: &str) -> Target {
        let mut t = Target {
            provider: "vertex_ai".into(),
            model: model.into(),
            region: Some("europe-west4".into()),
            ..Default::default()
        };
        t.credentials.insert("access_token".into(), Secret::new("ya29.tok"));
        t.credentials.insert("vertex_project".into(), Secret::new("proj-1"));
        t
    }

    #[test]
    fn gemini_and_claude_urls() {
        let conv = decode_request(json!({"model": "x", "messages": [{"role": "user", "content": "hi"}]})).unwrap();
        let g = VertexAdapter::default()
            .build_chat(&conv, &target("gemini-2.5-pro"), &mut TransformReport::default())
            .unwrap();
        assert_eq!(
            g.url,
            "https://europe-west4-aiplatform.googleapis.com/v1/projects/proj-1/locations/europe-west4/publishers/google/models/gemini-2.5-pro:generateContent"
        );
        assert!(g.headers.contains(&("authorization".into(), "Bearer ya29.tok".into())));
        assert!(g.body.get("contents").is_some());

        let mut sconv = conv.clone();
        sconv.stream = true;
        let c = VertexAdapter::default()
            .build_chat(&sconv, &target("claude-sonnet-4@20250514"), &mut TransformReport::default())
            .unwrap();
        assert!(c.url.ends_with("/publishers/anthropic/models/claude-sonnet-4@20250514:streamRawPredict"));
        assert_eq!(c.body["anthropic_version"], ANTHROPIC_VERSION);
        assert!(c.body.get("model").is_none());
        assert_eq!(c.body["stream"], true);
    }

    #[test]
    fn global_location_and_missing_project() {
        let conv = decode_request(json!({"model": "x", "messages": [{"role": "user", "content": "hi"}]})).unwrap();
        let mut t = target("gemini-2.5-flash");
        t.region = Some("global".into());
        let g = VertexAdapter::default().build_chat(&conv, &t, &mut TransformReport::default()).unwrap();
        assert!(g.url.starts_with("https://aiplatform.googleapis.com/v1/projects/proj-1/locations/global/"));
        if env("VERTEX_PROJECT").is_none() && env("GOOGLE_CLOUD_PROJECT").is_none() {
            t.credentials.remove("vertex_project");
            assert!(
                VertexAdapter::default()
                    .build_chat(&conv, &t, &mut TransformReport::default())
                    .unwrap_err()
                    .message
                    .contains("project")
            );
        }
    }
}
