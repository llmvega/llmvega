//! Amazon SageMaker real-time endpoints serving a chat model with the OpenAI messages format
//! (vLLM, LMI and TGI containers), at `runtime.sagemaker.<region>.amazonaws.com/endpoints/<name>/`
//! `invocations` or, streaming, `invocations-response-stream`. The deployment's `model` is the
//! endpoint name; `sagemaker_inference_component` names an inference component on a shared
//! endpoint.
//!
//! Requests are SigV4-signed (service `sagemaker`) with the same AWS credentials as Bedrock,
//! including an assumed role. A streamed answer arrives as an AWS event stream whose `PayloadPart`
//! events carry the container's own server-sent events in pieces, which are joined back into
//! lines here. Embeddings use the Text Embeddings Inference format (`{"inputs": [...]}`).

use std::time::{Duration, SystemTime};

use lv_http::SseEvent;
use lv_types::{
    Conversation, EmbeddingInput, EmbeddingOutput, EmbeddingRequest, EmbeddingVector, ErrorKind, LvError, ModelOutput,
    OutputDelta, TransformReport,
    wire::openai_chat::{self, EncodeOptions},
};
use serde_json::{Value, json};

use crate::{
    HttpRequest, ProviderAdapter, StreamFormat, StreamParser, Target, errors,
    openai::{OpenAiAdapter, OpenAiQuirks},
    sigv4,
};

const COMPONENT_HEADER: &str = "x-amzn-sagemaker-inference-component";

#[derive(Debug, Default)]
pub struct SageMakerAdapter {
    assume_role: crate::auth::AwsAssumeRole,
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn region(target: &Target) -> Result<String, LvError> {
    target.region.clone().or_else(|| env("AWS_REGION")).or_else(|| env("AWS_DEFAULT_REGION")).ok_or_else(|| {
        LvError::bad_request("sagemaker deployments need `region` (or AWS_REGION)").with_provider("sagemaker")
    })
}

/// A signed POST of `body` to the endpoint's `action`.
fn signed(target: &Target, action: &str, body: Value) -> Result<HttpRequest, LvError> {
    let region = region(target)?;
    let base = target.api_base.clone().unwrap_or_else(|| format!("https://runtime.sagemaker.{region}.amazonaws.com"));
    let base = base.trim_end_matches('/');
    let path = format!("/endpoints/{}/{action}", sigv4::uri_encode(&target.model, false));
    let creds = crate::auth::static_aws_credentials(target).ok_or_else(|| {
        LvError::new(
            ErrorKind::Authentication,
            "no AWS credentials for sagemaker: set credentials.aws_access_key_id/aws_secret_access_key, the AWS_* environment variables, or a role to assume",
        )
        .with_provider("sagemaker")
    })?;
    let host = base.split("://").nth(1).unwrap_or(base).split('/').next().unwrap_or_default();
    let prefix = base.split("://").nth(1).and_then(|r| r.find('/').map(|at| &r[at..])).unwrap_or("");
    let payload = serde_json::to_vec(&body).map_err(|e| LvError::internal(e.to_string()))?;
    let mut headers = sigv4::sign_post(
        host,
        &sigv4::uri_encode(&format!("{prefix}{path}"), true),
        &payload,
        &creds,
        &region,
        "sagemaker",
        SystemTime::now(),
    );
    if let Some(component) = target.credential("sagemaker_inference_component") {
        headers.push((COMPONENT_HEADER.into(), component));
    }
    headers.extend(target.headers.iter().map(|(k, v)| (k.to_lowercase(), v.clone())));
    Ok(HttpRequest { url: format!("{base}{path}"), headers, body })
}

impl ProviderAdapter for SageMakerAdapter {
    fn id(&self) -> &str {
        "sagemaker"
    }

    fn credential_source(&self) -> Option<&dyn crate::auth::CredentialSource> {
        Some(&self.assume_role)
    }

    fn stream_format(&self, _target: &Target) -> StreamFormat {
        StreamFormat::AwsEventStream
    }

    fn build_chat(
        &self,
        conv: &Conversation,
        target: &Target,
        report: &mut TransformReport,
    ) -> Result<HttpRequest, LvError> {
        let opts = EncodeOptions {
            provider: "sagemaker",
            model: &target.model,
            passthrough_extra_params: true,
            use_max_completion_tokens: false,
            supports_top_k: true,
        };
        let mut body = openai_chat::encode_request(conv, &opts, report);
        // The endpoint is the model; containers either ignore `model` or refuse a name they do not
        // know, so none is sent.
        if let Some(obj) = body.as_object_mut() {
            obj.remove("model");
        }
        let action = if conv.stream { "invocations-response-stream" } else { "invocations" };
        signed(target, action, body)
    }

    fn parse_chat(&self, body: &Value, target: &Target) -> Result<ModelOutput, LvError> {
        let mut out = openai_chat::parse_response(body).map_err(|e| e.with_provider("sagemaker"))?;
        if out.model.is_empty() {
            out.model = target.model.clone();
        }
        Ok(out)
    }

    fn stream_parser(&self, target: &Target) -> Box<dyn StreamParser> {
        Box::new(SageMakerStreamParser {
            inner: OpenAiAdapter::new("sagemaker", None, None, OpenAiQuirks::default()).stream_parser(target),
            buffer: String::new(),
        })
    }

    fn classify_error(&self, status: u16, retry_after: Option<Duration>, body: &str) -> LvError {
        // A model's own error comes back as a 424 whose `OriginalStatusCode` says what it was.
        let status = if status == 424 {
            serde_json::from_str::<Value>(body)
                .ok()
                .and_then(|v| v.get("OriginalStatusCode").and_then(Value::as_u64))
                .map(|s| s as u16)
                .unwrap_or(status)
        } else {
            status
        };
        errors::from_openai_style("sagemaker", status, retry_after, body)
    }

    fn build_embedding(&self, req: &EmbeddingRequest, target: &Target) -> Result<HttpRequest, LvError> {
        let inputs = req
            .inputs
            .iter()
            .map(|i| match i {
                EmbeddingInput::Text(t) => Ok(json!(t)),
                EmbeddingInput::Tokens(_) => {
                    Err(LvError::new(ErrorKind::UnsupportedParams, "sagemaker embeds text only, not token arrays")
                        .with_provider("sagemaker"))
                }
            })
            .collect::<Result<Vec<_>, _>>()?;
        signed(target, "invocations", json!({"inputs": inputs}))
    }

    fn parse_embedding(&self, body: &Value, target: &Target) -> Result<EmbeddingOutput, LvError> {
        // TEI answers with a bare array of vectors; an OpenAI-style `data` is accepted as well.
        let vectors: Vec<&Value> = match body {
            Value::Array(a) => a.iter().collect(),
            _ => body
                .get("data")
                .and_then(Value::as_array)
                .map(|d| d.iter().filter_map(|i| i.get("embedding")).collect())
                .or_else(|| body.get("embeddings").and_then(Value::as_array).map(|a| a.iter().collect()))
                .ok_or_else(|| {
                    LvError::internal("sagemaker embedding response has no vectors").with_provider("sagemaker")
                })?,
        };
        Ok(EmbeddingOutput {
            model: target.model.clone(),
            data: vectors
                .into_iter()
                .map(|v| {
                    EmbeddingVector::Float(
                        v.as_array().into_iter().flatten().filter_map(Value::as_f64).map(|f| f as f32).collect(),
                    )
                })
                .collect(),
            usage: Default::default(),
        })
    }
}

/// Joins the `PayloadPart` pieces into lines and hands each `data:` line (or bare JSON line) to the
/// OpenAI chunk parser.
struct SageMakerStreamParser {
    inner: Box<dyn StreamParser>,
    buffer: String,
}

fn exception_status(kind: &str) -> u16 {
    match kind {
        "ModelStreamError" => 424,
        "InternalStreamFailure" => 500,
        "ThrottlingException" => 429,
        "ValidationError" => 400,
        _ => 500,
    }
}

impl StreamParser for SageMakerStreamParser {
    fn parse(&mut self, event: &SseEvent) -> Result<Option<Vec<OutputDelta>>, LvError> {
        let kind = event.event.as_deref().unwrap_or_default();
        if let Some(exc) = kind.strip_prefix("exception:") {
            return Err(errors::from_openai_style("sagemaker", exception_status(exc), None, &event.data));
        }
        if kind != "PayloadPart" {
            return Ok(Some(vec![]));
        }
        self.buffer.push_str(&event.data);
        let mut out = Vec::new();
        while let Some(at) = self.buffer.find('\n') {
            let line: String = self.buffer.drain(..=at).collect();
            let line = line.trim();
            let data = match line.strip_prefix("data:") {
                Some(d) => d.trim(),
                None if line.starts_with('{') => line,
                None => continue,
            };
            match self.inner.parse(&SseEvent { data: data.to_string(), ..Default::default() })? {
                Some(deltas) => out.extend(deltas),
                None => return Ok(if out.is_empty() { None } else { Some(out) }),
            }
        }
        Ok(Some(out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Secret;
    use lv_types::wire::openai_chat::decode_request;

    fn target() -> Target {
        let mut t = Target {
            provider: "sagemaker".into(),
            model: "my-llama-endpoint".into(),
            region: Some("us-east-1".into()),
            ..Default::default()
        };
        t.credentials.insert("aws_access_key_id".into(), Secret::new("AKIDEXAMPLE"));
        t.credentials.insert("aws_secret_access_key".into(), Secret::new("secret"));
        t
    }

    #[test]
    fn signs_the_invocation_without_a_model() {
        let a = SageMakerAdapter::default();
        let mut t = target();
        t.credentials.insert("sagemaker_inference_component".into(), Secret::new("ic-1"));
        let conv =
            decode_request(json!({"model": "x", "messages": [{"role": "user", "content": "hi"}], "stream": true}))
                .unwrap();
        let req = a.build_chat(&conv, &t, &mut TransformReport::default()).unwrap();
        assert_eq!(
            req.url,
            "https://runtime.sagemaker.us-east-1.amazonaws.com/endpoints/my-llama-endpoint/invocations-response-stream"
        );
        assert!(req.body.get("model").is_none());
        assert_eq!(req.body["stream"], true);
        let auth = req.headers.iter().find(|(k, _)| k == "authorization").map(|(_, v)| v.clone()).unwrap();
        assert!(auth.contains("/us-east-1/sagemaker/aws4_request"));
        assert!(req.headers.contains(&(COMPONENT_HEADER.into(), "ic-1".into())));
    }

    #[test]
    fn stream_pieces_are_joined_into_chunks() {
        let a = SageMakerAdapter::default();
        let mut p = a.stream_parser(&target());
        let part = |d: &str| SseEvent { event: Some("PayloadPart".into()), data: d.into(), ..Default::default() };
        let chunk = r#"data: {"id":"1","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"content":"Hel"}}]}"#;
        let (a1, a2) = chunk.split_at(40);
        assert!(p.parse(&part(a1)).unwrap().unwrap().is_empty());
        let deltas = p.parse(&part(&format!("{a2}\n\n"))).unwrap().unwrap();
        assert!(deltas.iter().any(|d| matches!(d, OutputDelta::Text { text, .. } if text == "Hel")));
        assert!(p.parse(&part("data: [DONE]\n\n")).unwrap().is_none());
        let err = p.parse(&SseEvent {
            event: Some("exception:ModelStreamError".into()),
            data: "{}".into(),
            ..Default::default()
        });
        assert!(err.is_err());
    }

    #[test]
    fn tei_embeddings() {
        let a = SageMakerAdapter::default();
        let req = EmbeddingRequest {
            model: "m".into(),
            inputs: vec![EmbeddingInput::Text("a".into())],
            ..Default::default()
        };
        let http = a.build_embedding(&req, &target()).unwrap();
        assert_eq!(http.body, json!({"inputs": ["a"]}));
        let out = a.parse_embedding(&json!([[0.5, 1.0]]), &target()).unwrap();
        assert_eq!(out.data, vec![EmbeddingVector::Float(vec![0.5, 1.0])]);
    }

    #[test]
    fn a_wrapped_model_error_keeps_its_status() {
        let a = SageMakerAdapter::default();
        let err = a.classify_error(424, None, r#"{"OriginalStatusCode": 429, "message": "busy"}"#);
        assert_eq!(err.kind, ErrorKind::RateLimit);
    }
}
