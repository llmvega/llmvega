//! Google Secret Manager. Credentials come as for a Vertex AI deployment: a static access token, a
//! service-account or authorized-user JSON (`google_credentials`, or
//! `GOOGLE_APPLICATION_CREDENTIALS`), or the metadata server where the gateway runs.

use std::collections::BTreeMap;

use base64::Engine as _;
use lv_config::GoogleSecretManagerConfig;
use lv_providers::{
    Target,
    auth::{CredentialSource as _, GoogleCredentials},
    sigv4::uri_encode,
};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

use crate::{credential_target, excerpt, transport};

pub(crate) struct Google {
    config: GoogleSecretManagerConfig,
    target: Target,
    source: GoogleCredentials,
}

/// Google's error message, from `{"error": {"message": ...}}`.
fn google_error(body: &str) -> String {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v["error"]["message"].as_str().map(String::from))
        .unwrap_or_else(|| excerpt(body))
}

impl Google {
    pub(crate) fn new(config: GoogleSecretManagerConfig) -> Self {
        // The Vertex AI credential source reads a service account from `vertex_credentials`.
        let credentials: BTreeMap<String, String> = config
            .credentials
            .iter()
            .map(|(k, v)| (if k == "google_credentials" { "vertex_credentials".into() } else { k.clone() }, v.clone()))
            .collect();
        let target = credential_target("google_secret_manager", None, &credentials);
        Self { config, target, source: GoogleCredentials::default() }
    }

    fn base(&self) -> String {
        self.config
            .endpoint
            .as_deref()
            .unwrap_or("https://secretmanager.googleapis.com")
            .trim_end_matches('/')
            .to_string()
    }

    /// A name is the secret's id in the configured project, or its whole resource name.
    fn secret_path(&self, name: &str) -> String {
        if name.starts_with("projects/") {
            uri_encode(name, true)
        } else {
            format!("projects/{}/secrets/{}", uri_encode(&self.config.project, false), uri_encode(name, false))
        }
    }

    pub(crate) async fn token(&self, http: &reqwest::Client) -> Result<String, String> {
        if let Some(token) = self.target.credential("access_token") {
            return Ok(token);
        }
        let resolved =
            self.source.resolve(http, &self.target).await.map_err(|e| format!("Google credentials: {}", e.message))?;
        resolved.get("access_token").cloned().ok_or_else(|| "Google credentials gave no access token".to_string())
    }

    async fn send(
        &self,
        http: &reqwest::Client,
        method: Method,
        url: String,
        body: Option<&Value>,
    ) -> Result<(StatusCode, String), String> {
        let mut rb = http.request(method, url).bearer_auth(self.token(http).await?);
        if let Some(body) = body {
            rb = rb.json(body);
        }
        let resp = rb.send().await.map_err(transport)?;
        let status = resp.status();
        Ok((status, resp.text().await.unwrap_or_default()))
    }

    pub(crate) async fn read(
        &self,
        http: &reqwest::Client,
        name: &str,
        version: Option<&str>,
    ) -> Result<String, String> {
        let version = uri_encode(version.unwrap_or("latest"), false);
        let url = format!("{}/v1/{}/versions/{version}:access", self.base(), self.secret_path(name));
        let (status, text) = self.send(http, Method::GET, url, None).await?;
        if status == StatusCode::NOT_FOUND {
            return Err("Google Secret Manager has no such secret (or version)".into());
        }
        if !status.is_success() {
            return Err(format!("Google Secret Manager answered {status}: {}", google_error(&text)));
        }
        let v: Value = serde_json::from_str(&text).map_err(|_| "the answer is not JSON".to_string())?;
        let data = v["payload"]["data"].as_str().ok_or_else(|| "the answer holds no payload".to_string())?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(data)
            .map_err(|_| "the payload is not base64".to_string())?;
        String::from_utf8(bytes).map_err(|_| "the secret is binary, not text".to_string())
    }

    /// Adds a version to the secret, creating the secret (replicated automatically) if needed.
    pub(crate) async fn write(&self, http: &reqwest::Client, name: &str, value: &str) -> Result<(), String> {
        let encoded = base64::engine::general_purpose::STANDARD.encode(value);
        let add = json!({"payload": {"data": encoded}});
        let add_url = format!("{}/v1/{}:addVersion", self.base(), self.secret_path(name));
        let (status, text) = self.send(http, Method::POST, add_url.clone(), Some(&add)).await?;
        if status.is_success() {
            return Ok(());
        }
        if status != StatusCode::NOT_FOUND || name.starts_with("projects/") {
            return Err(format!("Google Secret Manager answered {status}: {}", google_error(&text)));
        }
        let create_url = format!(
            "{}/v1/projects/{}/secrets?secretId={}",
            self.base(),
            uri_encode(&self.config.project, false),
            uri_encode(name, false)
        );
        let create = json!({"replication": {"automatic": {}}});
        let (status, text) = self.send(http, Method::POST, create_url, Some(&create)).await?;
        // Another instance may have created it a moment ago.
        if !status.is_success() && status != StatusCode::CONFLICT {
            return Err(format!("Google Secret Manager answered {status}: {}", google_error(&text)));
        }
        let (status, text) = self.send(http, Method::POST, add_url, Some(&add)).await?;
        if status.is_success() {
            Ok(())
        } else {
            Err(format!("Google Secret Manager answered {status}: {}", google_error(&text)))
        }
    }
}
