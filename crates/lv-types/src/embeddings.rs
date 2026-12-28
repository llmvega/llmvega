use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::{LvError, Usage};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum EmbeddingInput {
    Text(String),
    Tokens(Vec<u32>),
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EmbeddingRequest {
    pub model: String,
    pub inputs: Vec<EmbeddingInput>,
    pub dimensions: Option<u32>,
    /// `float` (default) or `base64`.
    pub encoding_format: Option<String>,
    pub user: Option<String>,
    pub extra_params: Map<String, Value>,
}

impl EmbeddingRequest {
    /// Decodes an OpenAI `/v1/embeddings` body.
    pub fn from_openai(body: Value) -> Result<Self, LvError> {
        let Value::Object(mut obj) = body else {
            return Err(LvError::bad_request("request body must be a JSON object"));
        };
        let model = match obj.remove("model") {
            Some(Value::String(m)) if !m.is_empty() => m,
            _ => return Err(LvError::bad_request("`model` is required").with_param("model")),
        };
        let inputs = match obj.remove("input") {
            Some(Value::String(s)) => vec![EmbeddingInput::Text(s)],
            Some(Value::Array(items)) if !items.is_empty() => {
                if items.iter().all(Value::is_number) {
                    vec![EmbeddingInput::Tokens(parse_tokens(&items)?)]
                } else {
                    items
                        .into_iter()
                        .map(|item| match item {
                            Value::String(s) => Ok(EmbeddingInput::Text(s)),
                            Value::Array(toks) => Ok(EmbeddingInput::Tokens(parse_tokens(&toks)?)),
                            _ => Err(invalid_input()),
                        })
                        .collect::<Result<_, _>>()?
                }
            }
            _ => return Err(invalid_input()),
        };
        let dimensions = obj
            .remove("dimensions")
            .map(|v| {
                v.as_u64().map(|d| d as u32).ok_or_else(|| {
                    LvError::bad_request("`dimensions` must be a positive integer").with_param("dimensions")
                })
            })
            .transpose()?;
        let encoding_format = obj.remove("encoding_format").and_then(|v| v.as_str().map(String::from));
        let user = obj.remove("user").and_then(|v| v.as_str().map(String::from));
        Ok(Self { model, inputs, dimensions, encoding_format, user, extra_params: obj })
    }
}

fn parse_tokens(items: &[Value]) -> Result<Vec<u32>, LvError> {
    items.iter().map(|t| t.as_u64().map(|t| t as u32).ok_or_else(invalid_input)).collect()
}

fn invalid_input() -> LvError {
    LvError::bad_request("`input` must be a non-empty string, array of strings, or array of token arrays")
        .with_param("input")
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum EmbeddingVector {
    Float(Vec<f32>),
    Base64(String),
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EmbeddingOutput {
    pub model: String,
    pub data: Vec<EmbeddingVector>,
    pub usage: Usage,
}

impl EmbeddingOutput {
    pub fn to_openai(&self) -> Value {
        let data: Vec<Value> = self
            .data
            .iter()
            .enumerate()
            .map(|(i, v)| serde_json::json!({"object": "embedding", "index": i, "embedding": v}))
            .collect();
        serde_json::json!({
            "object": "list",
            "data": data,
            "model": self.model,
            "usage": {"prompt_tokens": self.usage.prompt_tokens, "total_tokens": self.usage.total_tokens},
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn decodes_all_input_shapes() {
        let r = EmbeddingRequest::from_openai(json!({"model": "m", "input": "hi"})).unwrap();
        assert_eq!(r.inputs, vec![EmbeddingInput::Text("hi".into())]);
        let r = EmbeddingRequest::from_openai(json!({"model": "m", "input": ["a", "b"]})).unwrap();
        assert_eq!(r.inputs.len(), 2);
        let r = EmbeddingRequest::from_openai(json!({"model": "m", "input": [1, 2, 3]})).unwrap();
        assert_eq!(r.inputs, vec![EmbeddingInput::Tokens(vec![1, 2, 3])]);
        let r = EmbeddingRequest::from_openai(json!({"model": "m", "input": [[1], [2]], "foo": 1})).unwrap();
        assert_eq!(r.inputs.len(), 2);
        assert_eq!(r.extra_params["foo"], 1);
    }

    #[test]
    fn rejects_bad_input() {
        assert!(EmbeddingRequest::from_openai(json!({"model": "m", "input": []})).is_err());
        assert!(EmbeddingRequest::from_openai(json!({"model": "m", "input": [{}]})).is_err());
        assert!(EmbeddingRequest::from_openai(json!({"input": "x"})).is_err());
    }
}
