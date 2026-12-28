//! A secret store of your own, behind `GET` and `PUT {url}/secrets/{name}` (see
//! `lv_config::CustomSecretManagerConfig`).

use lv_config::CustomSecretManagerConfig;
use lv_providers::sigv4::uri_encode;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

use crate::{excerpt, transport};

pub(crate) struct Custom {
    config: CustomSecretManagerConfig,
}

impl Custom {
    pub(crate) fn new(config: CustomSecretManagerConfig) -> Self {
        Self { config }
    }

    fn request(
        &self,
        http: &reqwest::Client,
        method: Method,
        name: &str,
        version: Option<&str>,
    ) -> reqwest::RequestBuilder {
        let mut url = format!("{}/secrets/{}", self.config.url.trim_end_matches('/'), uri_encode(name, true));
        if let Some(v) = version {
            url.push_str(&format!("?version={}", uri_encode(v, false)));
        }
        let mut rb = http.request(method, url);
        for (k, v) in &self.config.headers {
            rb = rb.header(k, v);
        }
        rb
    }

    pub(crate) async fn read(
        &self,
        http: &reqwest::Client,
        name: &str,
        version: Option<&str>,
    ) -> Result<String, String> {
        let resp = self.request(http, Method::GET, name, version).send().await.map_err(transport)?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if status == StatusCode::NOT_FOUND {
            return Err("the secret manager has no such secret (or version)".into());
        }
        if !status.is_success() {
            return Err(format!("the secret manager answered {status}: {}", excerpt(&text)));
        }
        let v: Value = serde_json::from_str(&text).map_err(|_| "the answer is not JSON".to_string())?;
        v["value"].as_str().map(String::from).ok_or_else(|| "the answer has no `value` string".to_string())
    }

    pub(crate) async fn write(&self, http: &reqwest::Client, name: &str, value: &str) -> Result<(), String> {
        let resp = self
            .request(http, Method::PUT, name, None)
            .json(&json!({"value": value}))
            .send()
            .await
            .map_err(transport)?;
        let status = resp.status();
        if status.is_success() {
            Ok(())
        } else {
            Err(format!("the secret manager answered {status}: {}", excerpt(&resp.text().await.unwrap_or_default())))
        }
    }
}
