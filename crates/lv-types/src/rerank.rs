use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::LvError;

/// A rerank request in the widely used Cohere-compatible shape (`/v1/rerank`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RerankRequest {
    pub model: String,
    pub query: String,
    pub documents: Vec<String>,
    pub top_n: Option<u32>,
    pub return_documents: bool,
    pub max_tokens_per_doc: Option<u32>,
    pub extra_params: Map<String, Value>,
}

impl RerankRequest {
    pub fn from_json(body: Value) -> Result<Self, LvError> {
        let Value::Object(mut obj) = body else {
            return Err(LvError::bad_request("request body must be a JSON object"));
        };
        let take_str = |obj: &mut Map<String, Value>, k: &str| match obj.remove(k) {
            Some(Value::String(s)) if !s.is_empty() => Ok(s),
            _ => Err(LvError::bad_request(format!("`{k}` is required")).with_param(k)),
        };
        let model = take_str(&mut obj, "model")?;
        let query = take_str(&mut obj, "query")?;
        let documents = match obj.remove("documents") {
            Some(Value::Array(docs)) if !docs.is_empty() => docs
                .into_iter()
                .map(|d| match d {
                    Value::String(s) => Ok(s),
                    Value::Object(o) => o.get("text").and_then(Value::as_str).map(String::from).ok_or_else(|| {
                        LvError::bad_request("document objects need a `text` field").with_param("documents")
                    }),
                    _ => Err(LvError::bad_request("documents must be strings or {\"text\": …} objects")
                        .with_param("documents")),
                })
                .collect::<Result<_, _>>()?,
            _ => return Err(LvError::bad_request("`documents` must be a non-empty array").with_param("documents")),
        };
        let top_n = obj.remove("top_n").and_then(|v| v.as_u64()).map(|v| v as u32);
        let return_documents = obj.remove("return_documents").and_then(|v| v.as_bool()).unwrap_or(false);
        let max_tokens_per_doc = obj.remove("max_tokens_per_doc").and_then(|v| v.as_u64()).map(|v| v as u32);
        Ok(Self { model, query, documents, top_n, return_documents, max_tokens_per_doc, extra_params: obj })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RerankResult {
    pub index: u32,
    pub relevance_score: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RerankOutput {
    pub id: String,
    /// Sorted by descending relevance.
    pub results: Vec<RerankResult>,
    /// Billed search units (Cohere-style pricing), when reported.
    pub search_units: Option<u64>,
    pub input_tokens: Option<u64>,
}

impl RerankOutput {
    pub fn to_json(&self, req: &RerankRequest) -> Value {
        let results: Vec<Value> = self
            .results
            .iter()
            .map(|r| {
                let mut v = json!({"index": r.index, "relevance_score": r.relevance_score});
                if req.return_documents
                    && let Some(doc) = req.documents.get(r.index as usize)
                {
                    v["document"] = json!({"text": doc});
                }
                v
            })
            .collect();
        json!({
            "id": self.id,
            "results": results,
            "meta": {"billed_units": {"search_units": self.search_units, "input_tokens": self.input_tokens}},
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_strings_and_text_objects() {
        let r = RerankRequest::from_json(json!({
            "model": "m", "query": "q", "documents": ["a", {"text": "b"}], "top_n": 1, "return_documents": true
        }))
        .unwrap();
        assert_eq!(r.documents, vec!["a", "b"]);
        assert_eq!((r.top_n, r.return_documents), (Some(1), true));
        assert!(RerankRequest::from_json(json!({"model": "m", "query": "q", "documents": []})).is_err());
        assert!(RerankRequest::from_json(json!({"model": "m", "documents": ["a"]})).is_err());
    }

    #[test]
    fn output_includes_documents_on_request() {
        let req =
            RerankRequest { documents: vec!["a".into(), "b".into()], return_documents: true, ..Default::default() };
        let out = RerankOutput { results: vec![RerankResult { index: 1, relevance_score: 0.9 }], ..Default::default() };
        assert_eq!(out.to_json(&req)["results"][0]["document"]["text"], "b");
    }
}
