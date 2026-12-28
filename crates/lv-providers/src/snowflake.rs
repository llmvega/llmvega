//! Snowflake Cortex, through its OpenAI-compatible chat API at
//! `<account>/api/v2/cortex/v1/chat/completions`, and Cortex embeddings at
//! `<account>/api/v2/cortex/inference:embed`.
//!
//! The account address is the deployment's `api_base`, else built from `snowflake_account` (or
//! `SNOWFLAKE_ACCOUNT`). Sign-in is a programmatic access token (`api_key` or `SNOWFLAKE_PAT`), or
//! a key-pair JWT — see [`crate::oauth::SnowflakeJwt`].

use lv_types::{EmbeddingInput, EmbeddingOutput, EmbeddingRequest, EmbeddingVector, ErrorKind, LvError, Usage};
use serde_json::{Value, json};

use crate::{
    HttpRequest, Target,
    auth::CredentialSource,
    oauth::SnowflakeJwt,
    openai::{OpenAiAdapter, OpenAiQuirks},
    openai_family::{Family, OpenAiFamilyAdapter, with_key},
};

const TOKEN_TYPE_HEADER: &str = "x-snowflake-authorization-token-type";

#[derive(Debug, Default)]
pub struct Snowflake {
    jwt: SnowflakeJwt,
}

pub type SnowflakeAdapter = OpenAiFamilyAdapter<Snowflake>;

impl Default for SnowflakeAdapter {
    fn default() -> Self {
        OpenAiFamilyAdapter(Snowflake::default())
    }
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// The account's address, without the Cortex path.
fn account_url(target: &Target) -> Result<String, LvError> {
    if let Some(base) = target.api_base.as_deref().filter(|b| !b.is_empty()) {
        let base = base.trim_end_matches('/');
        let base = base.strip_suffix("/api/v2/cortex/v1").unwrap_or(base);
        return Ok(base.to_string());
    }
    let account = target.credential("snowflake_account").or_else(|| env("SNOWFLAKE_ACCOUNT")).ok_or_else(|| {
        LvError::bad_request(
            "snowflake needs `api_base` (the account address) or snowflake_account / SNOWFLAKE_ACCOUNT",
        )
        .with_provider("snowflake")
    })?;
    let account = account.trim().to_lowercase().replace('_', "-");
    Ok(format!("https://{account}.snowflakecomputing.com"))
}

/// The bearer token and the token type Snowflake must be told about.
fn credentials(target: &Target) -> Result<(String, String), LvError> {
    if let Some(token) = target.credential("access_token") {
        let kind = target.credential("snowflake_token_type").unwrap_or_else(|| "OAUTH".into());
        return Ok((token, kind));
    }
    crate::resolve_api_key(target, Some("SNOWFLAKE_PAT"))
        .map(|pat| (pat, "PROGRAMMATIC_ACCESS_TOKEN".to_string()))
        .ok_or_else(|| {
            LvError::new(
                ErrorKind::Authentication,
                "no Snowflake credentials: set `api_key` (a programmatic access token), SNOWFLAKE_PAT, or a key pair (snowflake_private_key with snowflake_account and snowflake_user)",
            )
            .with_provider("snowflake")
        })
}

fn resolved(target: &Target) -> Result<Target, LvError> {
    let account = account_url(target)?;
    let (token, kind) = credentials(target)?;
    let mut t = with_key(target, format!("{account}/api/v2/cortex/v1"), token);
    t.headers.insert(TOKEN_TYPE_HEADER.into(), kind);
    Ok(t)
}

impl Family for Snowflake {
    fn id(&self) -> &'static str {
        "snowflake"
    }

    fn source(&self) -> &dyn CredentialSource {
        &self.jwt
    }

    fn resolve(&self, target: &Target) -> Result<(OpenAiAdapter, Target), LvError> {
        let quirks = OpenAiQuirks { use_max_completion_tokens: true, supports_embeddings: false, ..Default::default() };
        Ok((OpenAiAdapter::new("snowflake", None, None, quirks), resolved(target)?))
    }

    fn build_embedding(&self, req: &EmbeddingRequest, target: &Target) -> Option<Result<HttpRequest, LvError>> {
        Some((|| {
            let text = req
                .inputs
                .iter()
                .map(|i| match i {
                    EmbeddingInput::Text(t) => Ok(t.clone()),
                    EmbeddingInput::Tokens(_) => {
                        Err(LvError::new(ErrorKind::UnsupportedParams, "snowflake embeds text only, not token arrays")
                            .with_provider("snowflake"))
                    }
                })
                .collect::<Result<Vec<_>, _>>()?;
            let t = resolved(target)?;
            let account = t.api_base.as_deref().unwrap_or_default().trim_end_matches("/api/v2/cortex/v1");
            let token = t.api_key.as_ref().map(|k| k.expose().to_string()).unwrap_or_default();
            let mut headers = vec![
                ("content-type".to_string(), "application/json".to_string()),
                ("accept".to_string(), "application/json".to_string()),
                ("authorization".to_string(), format!("Bearer {token}")),
            ];
            headers.extend(t.headers.iter().map(|(k, v)| (k.to_lowercase(), v.clone())));
            Ok(HttpRequest {
                url: format!("{account}/api/v2/cortex/inference:embed"),
                headers,
                body: json!({"model": target.model, "text": text}),
            })
        })())
    }

    fn parse_embedding(&self, body: &Value, target: &Target) -> Option<Result<EmbeddingOutput, LvError>> {
        Some((|| {
            let data = body.get("data").and_then(Value::as_array).ok_or_else(|| {
                LvError::internal("snowflake embedding response has no `data`").with_provider("snowflake")
            })?;
            let mut items: Vec<(u64, Vec<f32>)> = data
                .iter()
                .enumerate()
                .map(|(i, d)| {
                    let index = d.get("index").and_then(Value::as_u64).unwrap_or(i as u64);
                    // Cortex nests each vector one level deeper than OpenAI: `[[0.1, ...]]`.
                    let emb = d.get("embedding");
                    let flat = match emb.and_then(Value::as_array) {
                        Some(a) if a.first().is_some_and(Value::is_array) => {
                            a[0].as_array().cloned().unwrap_or_default()
                        }
                        Some(a) => a.clone(),
                        None => vec![],
                    };
                    (index, flat.iter().filter_map(Value::as_f64).map(|f| f as f32).collect())
                })
                .collect();
            items.sort_by_key(|(i, _)| *i);
            let prompt = body.pointer("/usage/total_tokens").and_then(Value::as_u64).unwrap_or(0);
            Ok(EmbeddingOutput {
                model: body.get("model").and_then(Value::as_str).unwrap_or(&target.model).to_string(),
                data: items.into_iter().map(|(_, v)| EmbeddingVector::Float(v)).collect(),
                usage: Usage { prompt_tokens: prompt, total_tokens: prompt, ..Default::default() },
            })
        })())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ProviderAdapter, Secret};
    use lv_types::{TransformReport, wire::openai_chat::decode_request};

    fn conv() -> lv_types::Conversation {
        decode_request(json!({"model": "x", "messages": [{"role": "user", "content": "hi"}], "max_tokens": 9})).unwrap()
    }

    #[test]
    fn chat_goes_to_cortex_with_a_pat() {
        let a = SnowflakeAdapter::default();
        let mut t = Target {
            provider: "snowflake".into(),
            model: "claude-3-5-sonnet".into(),
            api_key: Some(Secret::new("pat-test")),
            ..Default::default()
        };
        t.credentials.insert("snowflake_account".into(), Secret::new("MYORG_ACCT1"));
        let req = a.build_chat(&conv(), &t, &mut TransformReport::default()).unwrap();
        assert_eq!(req.url, "https://myorg-acct1.snowflakecomputing.com/api/v2/cortex/v1/chat/completions");
        assert!(req.headers.contains(&("authorization".into(), "Bearer pat-test".into())));
        assert!(req.headers.contains(&(TOKEN_TYPE_HEADER.into(), "PROGRAMMATIC_ACCESS_TOKEN".into())));
        assert_eq!(req.body["max_completion_tokens"], 9);
    }

    #[test]
    fn a_key_pair_jwt_is_labelled_and_embeds_natively() {
        let a = SnowflakeAdapter::default();
        let mut t = Target {
            provider: "snowflake".into(),
            model: "snowflake-arctic-embed-m".into(),
            api_base: Some("https://acct.snowflakecomputing.com/api/v2/cortex/v1/".into()),
            ..Default::default()
        };
        t.credentials.insert("access_token".into(), Secret::new("jwt"));
        t.credentials.insert("snowflake_token_type".into(), Secret::new("KEYPAIR_JWT"));
        let req = EmbeddingRequest {
            model: "m".into(),
            inputs: vec![EmbeddingInput::Text("a".into()), EmbeddingInput::Text("b".into())],
            ..Default::default()
        };
        let http = a.build_embedding(&req, &t).unwrap();
        assert_eq!(http.url, "https://acct.snowflakecomputing.com/api/v2/cortex/inference:embed");
        assert!(http.headers.contains(&(TOKEN_TYPE_HEADER.into(), "KEYPAIR_JWT".into())));
        assert!(http.headers.contains(&("authorization".into(), "Bearer jwt".into())));
        assert_eq!(http.body, json!({"model": "snowflake-arctic-embed-m", "text": ["a", "b"]}));
    }

    #[test]
    fn nested_vectors_are_flattened() {
        let a = SnowflakeAdapter::default();
        let body = json!({"data": [
            {"index": 1, "embedding": [[0.5, 0.25]]},
            {"index": 0, "embedding": [[1.0, 2.0]]}
        ], "model": "e5", "usage": {"total_tokens": 4}});
        let out = a.parse_embedding(&body, &Target::default()).unwrap();
        assert_eq!(out.data, vec![EmbeddingVector::Float(vec![1.0, 2.0]), EmbeddingVector::Float(vec![0.5, 0.25])]);
        assert_eq!(out.usage.prompt_tokens, 4);
    }

    #[test]
    fn no_credentials_is_an_authentication_error() {
        if std::env::var("SNOWFLAKE_PAT").is_ok() {
            return;
        }
        let a = SnowflakeAdapter::default();
        let t = Target { provider: "snowflake".into(), api_base: Some("https://a".into()), ..Default::default() };
        let err = a.build_chat(&conv(), &t, &mut TransformReport::default()).unwrap_err();
        assert_eq!(err.kind, ErrorKind::Authentication);
    }
}
