//! JSON batches POSTed to a URL: `{"schema": "...", "events": [...]}`. With a signing secret, each
//! batch carries `x-llmvega-signature: t=<unix seconds>,v1=<hex HMAC-SHA256 of "<t>.<body>">`, so the
//! receiver can tell it came from here and is recent.

use std::collections::BTreeMap;

use async_trait::async_trait;
use hmac::{Hmac, Mac};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use sha2::Sha256;

use crate::{
    LogEvent, SCHEMA,
    exporter::{ExportError, Exporter, http_client},
};

const KIND: &str = "webhook";
pub const SIGNATURE_HEADER: &str = "x-llmvega-signature";

pub struct WebhookExporter {
    http: reqwest::Client,
    url: reqwest::Url,
    headers: HeaderMap,
    signing_secret: Option<Vec<u8>>,
}

impl WebhookExporter {
    pub fn new(url: &str, headers: &BTreeMap<String, String>, signing_secret: Option<&str>) -> Result<Self, String> {
        let url = reqwest::Url::parse(url).map_err(|_| "webhook: the URL is not valid".to_string())?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err("webhook: the URL must be http(s)".into());
        }
        Ok(Self {
            http: http_client(),
            url,
            headers: header_map(KIND, headers)?,
            signing_secret: signing_secret.map(|s| s.as_bytes().to_vec()),
        })
    }
}

/// Headers as given, refused rather than dropped when one is not valid.
pub(crate) fn header_map(kind: &str, headers: &BTreeMap<String, String>) -> Result<HeaderMap, String> {
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        let name =
            HeaderName::from_bytes(name.as_bytes()).map_err(|_| format!("{kind}: `{name}` is not a header name"))?;
        let mut value =
            HeaderValue::from_str(value).map_err(|_| format!("{kind}: the value of `{name}` is not valid"))?;
        value.set_sensitive(true);
        map.insert(name, value);
    }
    Ok(map)
}

/// The signature header's value for `body` sent at `timestamp`.
pub fn signature(secret: &[u8], timestamp: i64, body: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).expect("HMAC takes a key of any length");
    mac.update(timestamp.to_string().as_bytes());
    mac.update(b".");
    mac.update(body);
    format!("t={timestamp},v1={}", hex::encode(mac.finalize().into_bytes()))
}

#[async_trait]
impl Exporter for WebhookExporter {
    fn kind(&self) -> &'static str {
        KIND
    }

    async fn export(&self, events: &[LogEvent]) -> Result<(), ExportError> {
        let body = serde_json::to_vec(&serde_json::json!({ "schema": SCHEMA, "events": events }))
            .map_err(|_| ExportError::permanent("webhook: the events could not be written as JSON"))?;
        let mut request = self
            .http
            .post(self.url.clone())
            .headers(self.headers.clone())
            .header(reqwest::header::CONTENT_TYPE, "application/json");
        if let Some(secret) = &self.signing_secret {
            request = request.header(SIGNATURE_HEADER, signature(secret, chrono::Utc::now().timestamp(), &body));
        }
        let response = request.body(body).send().await.map_err(|e| ExportError::from_request(KIND, &e))?;
        if response.status().is_success() { Ok(()) } else { Err(ExportError::from_status(KIND, response.status())) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_signature_covers_the_time_and_the_body() {
        let one = signature(b"0123456789abcdef", 1_700_000_000, b"{}");
        assert!(one.starts_with("t=1700000000,v1="));
        assert_ne!(one, signature(b"0123456789abcdef", 1_700_000_001, b"{}"));
        assert_ne!(one, signature(b"0123456789abcdef", 1_700_000_000, b"{ }"));
        assert_ne!(one, signature(b"0123456789abcdeF", 1_700_000_000, b"{}"));
        // Checked against an independent HMAC-SHA256 (RFC 4231 style input: key, "t.body").
        let mut mac = Hmac::<Sha256>::new_from_slice(b"0123456789abcdef").unwrap();
        mac.update(b"1700000000.{}");
        assert_eq!(one, format!("t=1700000000,v1={}", hex::encode(mac.finalize().into_bytes())));
    }

    #[test]
    fn a_bad_header_is_refused_not_dropped() {
        let bad = BTreeMap::from([("x-token".to_string(), "line\nbreak".to_string())]);
        assert!(WebhookExporter::new("https://example.com/hook", &bad, None).is_err());
        assert!(WebhookExporter::new("ftp://example.com/hook", &BTreeMap::new(), None).is_err());
    }
}
