//! Bedrock embeddings through `InvokeModel` (`/model/{id}/invoke`) and rerank through the Rerank
//! API (`POST /rerank` on `bedrock-agent-runtime`), signed as Bedrock's other calls are.
//!
//! Embedding models by family:
//! - Amazon Titan Text Embeddings (`amazon.titan-embed-text-v1`, `-v2:0`) and Titan Multimodal
//!   Embeddings (`amazon.titan-embed-image-v1`): one text a call, so a longer list makes a call per
//!   text. `dimensions` is sent as each takes it (v1 takes none).
//! - Cohere Embed (`cohere.embed-english-v3`, `-multilingual-v3`, `cohere.embed-v4:0`): up to 96
//!   texts a call. `input_type` is the request's own, else `search_document`.
//! - Amazon Nova Multimodal Embeddings (`amazon.nova-2-multimodal-embeddings-v1:0`): one text a
//!   call, with `embedding_purpose` the request's own, else `GENERIC_INDEX`.
//!
//! Only Titan reports the tokens it read; the others' are estimated from the text.
//!
//! Rerank takes Amazon Rerank (`amazon.rerank-v1:0`) and Cohere Rerank (`cohere.rerank-v3-5:0`),
//! named by model ID (made into the foundation model's ARN for the region) or by a full ARN. A
//! deployment's `api_base`, when it has one, serves rerank too.

use lv_types::{
    EmbeddingInput, EmbeddingOutput, EmbeddingRequest, EmbeddingVector, ErrorKind, LvError, RerankOutput,
    RerankRequest, RerankResult, Usage,
};
use serde_json::{Value, json};

use crate::{HttpRequest, ProviderAdapter, Target, bedrock, sigv4};

const ID: &str = "bedrock";
const MOST_COHERE_TEXTS: usize = 96;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Family {
    TitanText,
    TitanMultimodal,
    Cohere,
    Nova,
}

fn family(model: &str) -> Option<Family> {
    let m = model.to_ascii_lowercase();
    if m.contains("titan-embed-text") {
        Some(Family::TitanText)
    } else if m.contains("titan-embed-image") {
        Some(Family::TitanMultimodal)
    } else if m.contains("cohere.embed") {
        Some(Family::Cohere)
    } else if m.contains("nova") && m.contains("embedding") {
        Some(Family::Nova)
    } else {
        None
    }
}

fn known(target: &Target) -> Result<Family, LvError> {
    family(&target.model).ok_or_else(|| {
        LvError::new(
            ErrorKind::UnsupportedParams,
            format!(
                "`{}` is not a Bedrock embedding model this gateway knows (Titan Text or Multimodal Embeddings, Cohere Embed, Nova Multimodal Embeddings)",
                target.model
            ),
        )
        .with_provider(ID)
    })
}

pub(crate) fn embedding_batch_limit(target: &Target) -> Option<usize> {
    match family(&target.model)? {
        Family::Cohere => Some(MOST_COHERE_TEXTS),
        Family::TitanText | Family::TitanMultimodal | Family::Nova => Some(1),
    }
}

fn texts(req: &EmbeddingRequest) -> Result<Vec<&str>, LvError> {
    req.inputs
        .iter()
        .map(|i| match i {
            EmbeddingInput::Text(t) => Ok(t.as_str()),
            EmbeddingInput::Tokens(_) => {
                Err(LvError::bad_request("bedrock embeddings accept text input only").with_param("input"))
            }
        })
        .collect()
}

fn one(texts: &[&str], fam: Family) -> Result<String, LvError> {
    match texts {
        [t] => Ok((*t).to_string()),
        _ => Err(LvError::internal(format!("{fam:?} embeds one text a call, given {}", texts.len()))),
    }
}

fn extra_str<'a>(req: &'a EmbeddingRequest, key: &str) -> Option<&'a str> {
    req.extra_params.get(key).and_then(Value::as_str)
}

fn embedding_body(req: &EmbeddingRequest, fam: Family) -> Result<Value, LvError> {
    let texts = texts(req)?;
    Ok(match fam {
        Family::TitanText => {
            let mut b = json!({"inputText": one(&texts, fam)?});
            if let Some(d) = req.dimensions {
                b["dimensions"] = json!(d);
            }
            b
        }
        Family::TitanMultimodal => {
            let mut b = json!({"inputText": one(&texts, fam)?});
            if let Some(d) = req.dimensions {
                b["embeddingConfig"] = json!({"outputEmbeddingLength": d});
            }
            b
        }
        Family::Cohere => {
            let mut b = json!({
                "texts": texts,
                "input_type": extra_str(req, "input_type").unwrap_or("search_document"),
                "embedding_types": ["float"],
            });
            if let Some(d) = req.dimensions {
                b["output_dimension"] = json!(d);
            }
            if let Some(t) = req.extra_params.get("truncate") {
                b["truncate"] = t.clone();
            }
            b
        }
        Family::Nova => {
            let mut params = json!({
                "embeddingPurpose": extra_str(req, "embedding_purpose").unwrap_or("GENERIC_INDEX"),
                "text": {"truncationMode": "END", "value": one(&texts, fam)?},
            });
            if let Some(d) = req.dimensions {
                params["embeddingDimension"] = json!(d);
            }
            json!({"taskType": "SINGLE_EMBEDDING", "singleEmbeddingParams": params})
        }
    })
}

fn invoke(adapter: &dyn ProviderAdapter, target: &Target, body: Value) -> Result<HttpRequest, LvError> {
    let payload = serde_json::to_vec(&body).map_err(|e| LvError::internal(e.to_string()))?;
    let path = format!("/model/{}/invoke", sigv4::uri_encode(&target.model, false));
    let (url, headers) = adapter.pass_through(target, "POST", &path, &payload)?;
    Ok(HttpRequest { url, headers, body })
}

pub(crate) fn build_embedding(
    adapter: &dyn ProviderAdapter,
    req: &EmbeddingRequest,
    target: &Target,
) -> Result<HttpRequest, LvError> {
    let fam = known(target)?;
    invoke(adapter, target, embedding_body(req, fam)?)
}

fn floats(v: &Value) -> Option<Vec<f32>> {
    Some(v.as_array()?.iter().filter_map(Value::as_f64).map(|f| f as f32).collect())
}

pub(crate) fn parse_embedding(body: &Value, target: &Target) -> Result<EmbeddingOutput, LvError> {
    let unreadable = || LvError::internal("bedrock embedding response has no embeddings").with_provider(ID);
    let (data, tokens) = match known(target)? {
        Family::TitanText | Family::TitanMultimodal => {
            let v = body.get("embedding").and_then(floats).ok_or_else(unreadable)?;
            (vec![v], body.get("inputTextTokenCount").and_then(Value::as_u64).unwrap_or(0))
        }
        Family::Cohere => {
            // With `embedding_types` the vectors are by type; without, a plain list.
            let list = body.pointer("/embeddings/float").or_else(|| body.get("embeddings"));
            let list = list.and_then(Value::as_array).ok_or_else(unreadable)?;
            (list.iter().map(|e| floats(e).ok_or_else(unreadable)).collect::<Result<_, _>>()?, 0)
        }
        Family::Nova => {
            let v = body.pointer("/embeddings/0/embedding").and_then(floats).ok_or_else(unreadable)?;
            (vec![v], 0)
        }
    };
    Ok(EmbeddingOutput {
        model: target.model.clone(),
        data: data.into_iter().map(EmbeddingVector::Float).collect(),
        usage: Usage::new(tokens, 0),
    })
}

fn model_arn(model: &str, region: &str) -> String {
    if model.starts_with("arn:") {
        model.to_string()
    } else {
        format!("arn:aws:bedrock:{region}::foundation-model/{model}")
    }
}

pub(crate) fn build_rerank(req: &RerankRequest, target: &Target) -> Result<HttpRequest, LvError> {
    let region = bedrock::region(target)?;
    let count = req.top_n.map_or(req.documents.len(), |n| (n as usize).min(req.documents.len()));
    let sources: Vec<Value> = req
        .documents
        .iter()
        .map(|d| json!({"type": "INLINE", "inlineDocumentSource": {"type": "TEXT", "textDocument": {"text": d}}}))
        .collect();
    let mut model = json!({"modelArn": model_arn(&target.model, &region)});
    if !req.extra_params.is_empty() {
        model["additionalModelRequestFields"] = Value::Object(req.extra_params.clone());
    }
    let body = json!({
        "queries": [{"type": "TEXT", "textQuery": {"text": req.query}}],
        "sources": sources,
        "rerankingConfiguration": {
            "type": "BEDROCK_RERANKING_MODEL",
            "bedrockRerankingConfiguration": {"numberOfResults": count, "modelConfiguration": model},
        },
    });
    let payload = serde_json::to_vec(&body).map_err(|e| LvError::internal(e.to_string()))?;
    let (url, headers) = bedrock::signed_to(
        target,
        &format!("https://bedrock-agent-runtime.{region}.amazonaws.com"),
        "POST",
        "/rerank",
        &payload,
    )?;
    Ok(HttpRequest { url, headers, body })
}

pub(crate) fn parse_rerank(body: &Value, _req: &RerankRequest) -> Result<RerankOutput, LvError> {
    let list = body
        .get("results")
        .and_then(Value::as_array)
        .ok_or_else(|| LvError::internal("bedrock rerank response has no `results`").with_provider(ID))?;
    let mut results: Vec<RerankResult> = list
        .iter()
        .filter_map(|r| {
            Some(RerankResult {
                index: r.get("index")?.as_u64()? as u32,
                relevance_score: r.get("relevanceScore")?.as_f64()?,
            })
        })
        .collect();
    results.sort_by(|a, b| b.relevance_score.total_cmp(&a.relevance_score));
    Ok(RerankOutput { results, ..Default::default() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Secret, registry::ProviderRegistry};

    fn target(model: &str) -> Target {
        let mut t =
            Target { provider: ID.into(), model: model.into(), region: Some("eu-west-1".into()), ..Default::default() };
        t.credentials.insert("aws_access_key_id".into(), Secret::new("AKID"));
        t.credentials.insert("aws_secret_access_key".into(), Secret::new("secret"));
        t
    }

    fn req(inputs: &[&str], dims: Option<u32>) -> EmbeddingRequest {
        EmbeddingRequest {
            inputs: inputs.iter().map(|t| EmbeddingInput::Text((*t).to_string())).collect(),
            dimensions: dims,
            ..Default::default()
        }
    }

    #[test]
    fn bodies_and_limits_by_family() {
        let titan = embedding_body(&req(&["a"], Some(256)), Family::TitanText).unwrap();
        assert_eq!(titan, json!({"inputText": "a", "dimensions": 256}));
        let cohere = embedding_body(&req(&["a", "b"], None), Family::Cohere).unwrap();
        assert_eq!(cohere["texts"], json!(["a", "b"]));
        assert_eq!(cohere["input_type"], "search_document");
        let nova = embedding_body(&req(&["a"], Some(1024)), Family::Nova).unwrap();
        assert_eq!(nova["singleEmbeddingParams"]["embeddingDimension"], 1024);
        assert_eq!(nova["singleEmbeddingParams"]["text"]["value"], "a");
        assert_eq!(embedding_batch_limit(&target("amazon.titan-embed-text-v2:0")), Some(1));
        assert_eq!(embedding_batch_limit(&target("us.cohere.embed-v4:0")), Some(96));
        assert_eq!(embedding_batch_limit(&target("amazon.nova-2-multimodal-embeddings-v1:0")), Some(1));
        assert_eq!(embedding_batch_limit(&target("anthropic.claude-3")), None);
    }

    #[test]
    fn signed_invoke_and_rerank() {
        let registry = ProviderRegistry::builtin();
        let adapter = registry.get(ID).unwrap();
        let http = adapter.build_embedding(&req(&["a"], None), &target("amazon.titan-embed-text-v2:0")).unwrap();
        assert_eq!(
            http.url,
            "https://bedrock-runtime.eu-west-1.amazonaws.com/model/amazon.titan-embed-text-v2%3A0/invoke"
        );
        assert!(
            http.headers.iter().any(|(k, v)| k == "authorization" && v.contains("/eu-west-1/bedrock/aws4_request"))
        );
        let e = adapter.build_embedding(&req(&["a"], None), &target("anthropic.claude-3")).unwrap_err();
        assert_eq!(e.kind, ErrorKind::UnsupportedParams);

        let rr = RerankRequest {
            query: "q".into(),
            documents: vec!["a".into(), "b".into()],
            top_n: Some(5),
            ..Default::default()
        };
        let http = adapter.build_rerank(&rr, &target("cohere.rerank-v3-5:0")).unwrap();
        assert_eq!(http.url, "https://bedrock-agent-runtime.eu-west-1.amazonaws.com/rerank");
        let config = &http.body["rerankingConfiguration"]["bedrockRerankingConfiguration"];
        assert_eq!(config["numberOfResults"], 2);
        assert_eq!(
            config["modelConfiguration"]["modelArn"],
            "arn:aws:bedrock:eu-west-1::foundation-model/cohere.rerank-v3-5:0"
        );
        let out = adapter
            .parse_rerank(
                &json!({"results": [{"index": 0, "relevanceScore": 0.2}, {"index": 1, "relevanceScore": 0.9}]}),
                &rr,
            )
            .unwrap();
        assert_eq!(out.results[0], RerankResult { index: 1, relevance_score: 0.9 });
    }

    #[test]
    fn parses_each_family() {
        let t = target("amazon.titan-embed-text-v2:0");
        let out = parse_embedding(&json!({"embedding": [0.5, 1.0], "inputTextTokenCount": 3}), &t).unwrap();
        assert_eq!((out.data.len(), out.usage.prompt_tokens), (1, 3));
        let c = target("cohere.embed-english-v3");
        let out = parse_embedding(&json!({"embeddings": {"float": [[0.1], [0.2]]}}), &c).unwrap();
        assert_eq!(out.data, vec![EmbeddingVector::Float(vec![0.1]), EmbeddingVector::Float(vec![0.2])]);
        let out = parse_embedding(&json!({"embeddings": [[0.1]]}), &c).unwrap();
        assert_eq!(out.data.len(), 1);
        let n = target("amazon.nova-2-multimodal-embeddings-v1:0");
        let out = parse_embedding(&json!({"embeddings": [{"embeddingType": "TEXT", "embedding": [0.3]}]}), &n).unwrap();
        assert_eq!(out.data, vec![EmbeddingVector::Float(vec![0.3])]);
    }
}
