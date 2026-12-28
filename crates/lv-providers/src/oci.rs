//! Oracle Cloud Infrastructure Generative AI: chat (`/20231130/actions/chat`, GENERIC format) and
//! embeddings (`/20231130/actions/embedText`).
//!
//! The deployment's `model` is a model id (on-demand) or a dedicated AI cluster endpoint's OCID.
//! Requests are signed with the API signing key of an OCI user (`oci_private_key`, PEM inline or a
//! file path, or `OCI_PRIVATE_KEY` / `OCI_PRIVATE_KEY_PATH`; `oci_tenancy`, `oci_user`,
//! `oci_fingerprint` or `OCI_TENANCY` / `OCI_USER` / `OCI_FINGERPRINT`). The compartment is
//! `oci_compartment_id` (or `OCI_COMPARTMENT_ID`), the tenancy when unset.
//!
//! Text conversations only for now: tool calls are refused rather than translated.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use lv_http::SseEvent;
use lv_types::{
    Conversation, EmbeddingInput, EmbeddingOutput, EmbeddingRequest, EmbeddingVector, ErrorKind, LvError, ModelOutput,
    OutputDelta, TransformReport,
    wire::openai_chat::{self, EncodeOptions},
};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::{
    HttpRequest, ProviderAdapter, StreamParser, Target, errors,
    openai::{OpenAiAdapter, OpenAiQuirks},
};

const API_VERSION: &str = "20231130";

#[derive(Debug, Default)]
pub struct OciAdapter;

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn get(target: &Target, name: &str, env_var: &str) -> Option<String> {
    target.credential(name).or_else(|| env(env_var))
}

fn auth_error(msg: impl Into<String>) -> LvError {
    LvError::new(ErrorKind::Authentication, msg).with_provider("oci")
}

struct SigningKey {
    key_id: String,
    pem: String,
    tenancy: String,
}

fn signing_key(target: &Target) -> Result<SigningKey, LvError> {
    let pem = match get(target, "oci_private_key", "OCI_PRIVATE_KEY") {
        Some(p) if p.contains("-----BEGIN") => p,
        Some(path) => read_key(&path)?,
        None => match env("OCI_PRIVATE_KEY_PATH") {
            Some(path) => read_key(&path)?,
            None => {
                return Err(auth_error(
                    "no OCI signing key: set oci_private_key (or OCI_PRIVATE_KEY / OCI_PRIVATE_KEY_PATH) with oci_tenancy, oci_user and oci_fingerprint",
                ));
            }
        },
    };
    let need = |name: &str, var: &str| {
        get(target, name, var).ok_or_else(|| auth_error(format!("OCI request signing needs {name} (or {var})")))
    };
    let tenancy = need("oci_tenancy", "OCI_TENANCY")?;
    let user = need("oci_user", "OCI_USER")?;
    let fingerprint = need("oci_fingerprint", "OCI_FINGERPRINT")?;
    Ok(SigningKey { key_id: format!("{tenancy}/{user}/{fingerprint}"), pem, tenancy })
}

fn read_key(path: &str) -> Result<String, LvError> {
    std::fs::read_to_string(path).map_err(|e| auth_error(format!("cannot read the OCI private key {path}: {e}")))
}

/// An HTTP date (RFC 7231), as OCI's signature expects in `date`.
pub(crate) fn http_date(t: SystemTime) -> String {
    const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let secs = t.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let (days, rem) = (secs / 86_400, secs % 86_400);
    let (y, m, d) = crate::sigv4::civil_from_days(days as i64);
    format!(
        "{}, {d:02} {} {y:04} {:02}:{:02}:{:02} GMT",
        DAYS[(days % 7) as usize],
        MONTHS[(m - 1) as usize],
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// The headers that sign a JSON POST of `body` to `url` with OCI's HTTP signature, version 1.
pub(crate) fn sign_post(
    url: &str,
    body: &[u8],
    key: &SigningKeyRef<'_>,
    now: SystemTime,
) -> Result<Vec<(String, String)>, LvError> {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let (host, path) = rest.find('/').map(|at| (&rest[..at], &rest[at..])).unwrap_or((rest, "/"));
    let date = http_date(now);
    let digest = base64::engine::general_purpose::STANDARD.encode(Sha256::digest(body));
    let length = body.len().to_string();
    let signing_string = format!(
        "(request-target): post {path}\ndate: {date}\nhost: {host}\nx-content-sha256: {digest}\ncontent-type: application/json\ncontent-length: {length}"
    );
    let encoding = jsonwebtoken::EncodingKey::from_rsa_pem(key.pem.as_bytes())
        .map_err(|e| auth_error(format!("invalid OCI private key: {e}")))?;
    let url_safe = jsonwebtoken::crypto::sign(signing_string.as_bytes(), &encoding, jsonwebtoken::Algorithm::RS256)
        .map_err(|e| auth_error(format!("cannot sign the OCI request: {e}")))?;
    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(url_safe)
        .map_err(|e| LvError::internal(format!("signature encoding: {e}")))?;
    let signature = base64::engine::general_purpose::STANDARD.encode(raw);
    let authorization = format!(
        "Signature version=\"1\",keyId=\"{}\",algorithm=\"rsa-sha256\",headers=\"(request-target) date host x-content-sha256 content-type content-length\",signature=\"{signature}\"",
        key.key_id
    );
    Ok(vec![
        ("content-type".into(), "application/json".into()),
        ("date".into(), date),
        ("x-content-sha256".into(), digest),
        ("content-length".into(), length),
        ("authorization".into(), authorization),
    ])
}

pub(crate) struct SigningKeyRef<'a> {
    pub key_id: &'a str,
    pub pem: &'a str,
}

fn base(target: &Target) -> Result<String, LvError> {
    if let Some(b) = target.api_base.as_deref().filter(|b| !b.is_empty()) {
        return Ok(b.trim_end_matches('/').to_string());
    }
    let region = target.region.clone().or_else(|| env("OCI_REGION")).ok_or_else(|| {
        LvError::bad_request("oci deployments need `region` (e.g. us-chicago-1), OCI_REGION or `api_base`")
            .with_provider("oci")
    })?;
    Ok(format!("https://inference.generativeai.{region}.oci.oraclecloud.com"))
}

fn serving_mode(model: &str) -> Value {
    if model.starts_with("ocid1.generativeaiendpoint") {
        json!({"servingType": "DEDICATED", "endpointId": model})
    } else {
        json!({"servingType": "ON_DEMAND", "modelId": model})
    }
}

/// A signed request carrying `body` to `action`, in the deployment's compartment.
fn signed(target: &Target, action: &str, mut body: Map<String, Value>) -> Result<HttpRequest, LvError> {
    let key = signing_key(target)?;
    let compartment = get(target, "oci_compartment_id", "OCI_COMPARTMENT_ID").unwrap_or_else(|| key.tenancy.clone());
    body.insert("compartmentId".into(), compartment.into());
    body.insert("servingMode".into(), serving_mode(&target.model));
    let body = Value::Object(body);
    let url = format!("{}/{API_VERSION}/actions/{action}", base(target)?);
    let payload = serde_json::to_vec(&body).map_err(|e| LvError::internal(e.to_string()))?;
    let mut headers =
        sign_post(&url, &payload, &SigningKeyRef { key_id: &key.key_id, pem: &key.pem }, SystemTime::now())?;
    headers.extend(target.headers.iter().map(|(k, v)| (k.to_lowercase(), v.clone())));
    Ok(HttpRequest { url, headers, body })
}

fn unsupported(msg: &str) -> LvError {
    LvError::new(ErrorKind::UnsupportedParams, msg).with_provider("oci")
}

/// An OpenAI message's content as GENERIC content parts.
fn content_parts(content: &Value) -> Result<Vec<Value>, LvError> {
    match content {
        Value::String(s) => Ok(vec![json!({"type": "TEXT", "text": s})]),
        Value::Array(parts) => parts
            .iter()
            .map(|p| match p.get("type").and_then(Value::as_str) {
                Some("text") => Ok(json!({"type": "TEXT", "text": p["text"]})),
                Some("image_url") => Ok(json!({"type": "IMAGE", "imageUrl": {"url": p.pointer("/image_url/url")}})),
                other => Err(unsupported(&format!("oci does not take `{}` content", other.unwrap_or("unknown")))),
            })
            .collect(),
        Value::Null => Ok(vec![]),
        _ => Err(unsupported("oci cannot read this message content")),
    }
}

/// The OpenAI encoding of `conv` as a GENERIC chat request.
fn chat_request(openai: &Value, stream: bool) -> Result<Value, LvError> {
    if openai.get("tools").is_some() || openai.get("tool_choice").is_some() {
        return Err(unsupported("tool calling through oci is not supported yet"));
    }
    if openai.get("response_format").is_some_and(|f| f["type"] != "text") {
        return Err(unsupported("structured output through oci is not supported yet"));
    }
    let messages = openai["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|m| {
            let role = match m["role"].as_str().unwrap_or_default() {
                "system" | "developer" => "SYSTEM",
                "user" => "USER",
                "assistant" => "ASSISTANT",
                other => return Err(unsupported(&format!("oci does not take `{other}` messages"))),
            };
            if m.get("tool_calls").is_some() {
                return Err(unsupported("tool calling through oci is not supported yet"));
            }
            Ok(json!({"role": role, "content": content_parts(&m["content"])?}))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut req = Map::new();
    req.insert("apiFormat".into(), "GENERIC".into());
    req.insert("messages".into(), messages.into());
    for (from, to) in [
        ("max_tokens", "maxTokens"),
        ("max_completion_tokens", "maxTokens"),
        ("temperature", "temperature"),
        ("top_p", "topP"),
        ("top_k", "topK"),
        ("frequency_penalty", "frequencyPenalty"),
        ("presence_penalty", "presencePenalty"),
        ("seed", "seed"),
        ("stop", "stop"),
        ("n", "numGenerations"),
    ] {
        if let Some(v) = openai.get(from).filter(|v| !v.is_null()) {
            req.insert(to.into(), v.clone());
        }
    }
    if stream {
        req.insert("isStream".into(), true.into());
        req.insert("streamOptions".into(), json!({"isIncludeUsage": true}));
    }
    Ok(Value::Object(req))
}

fn finish_reason(r: &str) -> &str {
    match r {
        "COMPLETE" | "stop" | "STOP" => "stop",
        "MAX_TOKENS" | "length" | "LENGTH" => "length",
        "CONTENT_FILTER" | "content_filter" => "content_filter",
        other => other,
    }
}

fn text_of(message: &Value) -> String {
    message
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|p| p.get("text").and_then(Value::as_str))
        .collect()
}

fn usage(u: &Value) -> Value {
    json!({
        "prompt_tokens": u.get("promptTokens").and_then(Value::as_u64).unwrap_or(0),
        "completion_tokens": u.get("completionTokens").and_then(Value::as_u64).unwrap_or(0),
        "total_tokens": u.get("totalTokens").and_then(Value::as_u64).unwrap_or(0),
    })
}

impl ProviderAdapter for OciAdapter {
    fn id(&self) -> &str {
        "oci"
    }

    fn build_chat(
        &self,
        conv: &Conversation,
        target: &Target,
        report: &mut TransformReport,
    ) -> Result<HttpRequest, LvError> {
        let opts = EncodeOptions {
            provider: "oci",
            model: &target.model,
            passthrough_extra_params: false,
            use_max_completion_tokens: false,
            supports_top_k: true,
        };
        let openai = openai_chat::encode_request(conv, &opts, report);
        let mut body = Map::new();
        body.insert("chatRequest".into(), chat_request(&openai, conv.stream)?);
        signed(target, "chat", body)
    }

    fn parse_chat(&self, body: &Value, target: &Target) -> Result<ModelOutput, LvError> {
        let resp = body
            .get("chatResponse")
            .ok_or_else(|| LvError::internal("oci response has no chatResponse").with_provider("oci"))?;
        let choices: Vec<Value> = resp
            .get("choices")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .enumerate()
            .map(|(i, c)| {
                json!({
                    "index": c.get("index").and_then(Value::as_u64).unwrap_or(i as u64),
                    "message": {"role": "assistant", "content": text_of(&c["message"])},
                    "finish_reason": finish_reason(c.get("finishReason").and_then(Value::as_str).unwrap_or("stop")),
                })
            })
            .collect();
        let openai = json!({
            "id": format!("oci-{}", SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)),
            "object": "chat.completion",
            "created": SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
            "model": body.get("modelId").and_then(Value::as_str).unwrap_or(&target.model),
            "choices": choices,
            "usage": usage(resp.get("usage").unwrap_or(&Value::Null)),
        });
        openai_chat::parse_response(&openai).map_err(|e| e.with_provider("oci"))
    }

    fn stream_parser(&self, target: &Target) -> Box<dyn StreamParser> {
        Box::new(OciStreamParser {
            inner: OpenAiAdapter::new("oci", None, None, OpenAiQuirks::default()).stream_parser(target),
            model: target.model.clone(),
            id: format!("oci-{}", SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)),
        })
    }

    fn classify_error(&self, status: u16, retry_after: Option<Duration>, body: &str) -> LvError {
        // `{"code": "...", "message": "..."}`
        let lifted = serde_json::from_str::<Value>(body)
            .ok()
            .filter(|v| v.get("error").is_none())
            .and_then(|v| Some(json!({"error": {"message": v.get("message")?, "code": v.get("code")}}).to_string()));
        errors::from_openai_style("oci", status, retry_after, lifted.as_deref().unwrap_or(body))
    }

    fn build_embedding(&self, req: &EmbeddingRequest, target: &Target) -> Result<HttpRequest, LvError> {
        let inputs = req
            .inputs
            .iter()
            .map(|i| match i {
                EmbeddingInput::Text(t) => Ok(json!(t)),
                EmbeddingInput::Tokens(_) => Err(unsupported("oci embeds text only, not token arrays")),
            })
            .collect::<Result<Vec<_>, _>>()?;
        if req.dimensions.is_some() {
            return Err(unsupported("oci embeddings do not take `dimensions`"));
        }
        let mut body = Map::new();
        body.insert("inputs".into(), inputs.into());
        body.insert("truncate".into(), "END".into());
        signed(target, "embedText", body)
    }

    fn parse_embedding(&self, body: &Value, target: &Target) -> Result<EmbeddingOutput, LvError> {
        let vectors = body
            .get("embeddings")
            .and_then(Value::as_array)
            .ok_or_else(|| LvError::internal("oci embedding response has no `embeddings`").with_provider("oci"))?;
        Ok(EmbeddingOutput {
            model: body.get("modelId").and_then(Value::as_str).unwrap_or(&target.model).to_string(),
            data: vectors
                .iter()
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

/// Turns each GENERIC stream event into an OpenAI chunk for the OpenAI chunk parser.
struct OciStreamParser {
    inner: Box<dyn StreamParser>,
    model: String,
    id: String,
}

impl StreamParser for OciStreamParser {
    fn parse(&mut self, event: &SseEvent) -> Result<Option<Vec<OutputDelta>>, LvError> {
        let data = event.data.trim();
        if data.is_empty() {
            return Ok(Some(vec![]));
        }
        if data == "[DONE]" {
            return Ok(None);
        }
        let v: Value = serde_json::from_str(data).map_err(|e| {
            LvError::new(ErrorKind::ApiConnection, format!("malformed stream event: {e}")).with_provider("oci")
        })?;
        let mut delta = json!({});
        if let Some(m) = v.get("message") {
            delta["content"] = text_of(m).into();
        }
        let finish = v.get("finishReason").and_then(Value::as_str).map(|r| finish_reason(r).to_string());
        let mut chunk = json!({
            "id": self.id,
            "object": "chat.completion.chunk",
            "created": 0,
            "model": self.model,
            "choices": [{"index": v.get("index").and_then(Value::as_u64).unwrap_or(0), "delta": delta, "finish_reason": finish}],
        });
        if let Some(u) = v.get("usage") {
            chunk["usage"] = usage(u);
        }
        self.inner.parse(&SseEvent { data: chunk.to_string(), ..Default::default() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Secret;
    use lv_types::wire::openai_chat::decode_request;

    const KEY: &str = include_str!("../tests/fixtures/test-service-account-key.pem");

    fn target() -> Target {
        let mut t = Target {
            provider: "oci".into(),
            model: "meta.llama-3.3-70b-instruct".into(),
            region: Some("us-chicago-1".into()),
            ..Default::default()
        };
        for (k, v) in [
            ("oci_private_key", KEY),
            ("oci_tenancy", "ocid1.tenancy.oc1..t"),
            ("oci_user", "ocid1.user.oc1..u"),
            ("oci_fingerprint", "aa:bb"),
        ] {
            t.credentials.insert(k.into(), Secret::new(v));
        }
        t
    }

    #[test]
    fn http_dates() {
        assert_eq!(http_date(UNIX_EPOCH), "Thu, 01 Jan 1970 00:00:00 GMT");
        assert_eq!(http_date(UNIX_EPOCH + Duration::from_secs(1_700_000_000)), "Tue, 14 Nov 2023 22:13:20 GMT");
    }

    #[test]
    fn the_signature_verifies_with_the_public_key() {
        let body = br#"{"a":1}"#;
        let headers = sign_post(
            "https://inference.generativeai.us-chicago-1.oci.oraclecloud.com/20231130/actions/chat",
            body,
            &SigningKeyRef { key_id: "t/u/f", pem: KEY },
            UNIX_EPOCH + Duration::from_secs(1_700_000_000),
        )
        .unwrap();
        let get = |k: &str| headers.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone()).unwrap();
        assert_eq!(get("x-content-sha256"), base64::engine::general_purpose::STANDARD.encode(Sha256::digest(body)));
        let auth = get("authorization");
        assert!(auth.starts_with("Signature version=\"1\",keyId=\"t/u/f\",algorithm=\"rsa-sha256\""));
        let sig = auth.rsplit("signature=\"").next().unwrap().trim_end_matches('"');
        let raw = base64::engine::general_purpose::STANDARD.decode(sig).unwrap();
        let signing_string = format!(
            "(request-target): post /20231130/actions/chat\ndate: Tue, 14 Nov 2023 22:13:20 GMT\nhost: inference.generativeai.us-chicago-1.oci.oraclecloud.com\nx-content-sha256: {}\ncontent-type: application/json\ncontent-length: 7",
            get("x-content-sha256")
        );
        let public = crate::oauth::rsa_public_key_der(KEY).unwrap();
        let decoding = jsonwebtoken::DecodingKey::from_rsa_der(&spki_to_pkcs1(&public));
        let ok = jsonwebtoken::crypto::verify(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw),
            signing_string.as_bytes(),
            &decoding,
            jsonwebtoken::Algorithm::RS256,
        )
        .unwrap();
        assert!(ok);
    }

    /// The RSAPublicKey inside a SubjectPublicKeyInfo (`DecodingKey::from_rsa_der` takes PKCS#1).
    fn spki_to_pkcs1(spki: &[u8]) -> Vec<u8> {
        let (_, seq, _) = crate::oauth::der_next(spki).unwrap();
        let (_, _algorithm, rest) = crate::oauth::der_next(seq).unwrap();
        let (_, bits, _) = crate::oauth::der_next(rest).unwrap();
        bits[1..].to_vec()
    }

    #[test]
    fn builds_a_generic_chat_request() {
        let conv = decode_request(json!({"model": "x", "max_tokens": 50, "temperature": 0.2, "stream": true,
            "messages": [{"role": "system", "content": "be brief"}, {"role": "user", "content": "hi"}]}))
        .unwrap();
        let req = OciAdapter.build_chat(&conv, &target(), &mut TransformReport::default()).unwrap();
        assert_eq!(req.url, "https://inference.generativeai.us-chicago-1.oci.oraclecloud.com/20231130/actions/chat");
        assert_eq!(req.body["compartmentId"], "ocid1.tenancy.oc1..t");
        assert_eq!(
            req.body["servingMode"],
            json!({"servingType": "ON_DEMAND", "modelId": "meta.llama-3.3-70b-instruct"})
        );
        let chat = &req.body["chatRequest"];
        assert_eq!(chat["apiFormat"], "GENERIC");
        assert_eq!(chat["messages"][0], json!({"role": "SYSTEM", "content": [{"type": "TEXT", "text": "be brief"}]}));
        assert_eq!(chat["maxTokens"], 50);
        assert_eq!(chat["isStream"], true);
    }

    #[test]
    fn refuses_tools() {
        let conv = decode_request(json!({"model": "x", "messages": [{"role": "user", "content": "hi"}],
            "tools": [{"type": "function", "function": {"name": "f", "parameters": {"type": "object"}}}]}))
        .unwrap();
        let err = OciAdapter.build_chat(&conv, &target(), &mut TransformReport::default()).unwrap_err();
        assert_eq!(err.kind, ErrorKind::UnsupportedParams);
    }

    #[test]
    fn parses_answers_and_stream_events() {
        let out = OciAdapter
            .parse_chat(
                &json!({"modelId": "meta.llama", "chatResponse": {"apiFormat": "GENERIC", "choices": [{"index": 0,
                    "message": {"role": "ASSISTANT", "content": [{"type": "TEXT", "text": "hello"}]}, "finishReason": "stop"}],
                    "usage": {"promptTokens": 5, "completionTokens": 1, "totalTokens": 6}}}),
                &target(),
            )
            .unwrap();
        assert_eq!(out.usage.as_ref().unwrap().prompt_tokens, 5);
        let mut p = OciAdapter.stream_parser(&target());
        let ev = |d: Value| SseEvent { data: d.to_string(), ..Default::default() };
        let deltas = p
            .parse(&ev(
                json!({"index": 0, "message": {"role": "ASSISTANT", "content": [{"type": "TEXT", "text": "Hi"}]}}),
            ))
            .unwrap()
            .unwrap();
        assert!(deltas.iter().any(|d| matches!(d, OutputDelta::Text { text, .. } if text == "Hi")));
    }
}
