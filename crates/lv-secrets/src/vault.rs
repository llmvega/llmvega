//! HashiCorp Vault (and OpenBao): a key/value secrets engine, version 1 or 2, signed in to with a
//! token, AppRole or Kubernetes.

use std::time::{Duration, Instant};

use lv_config::VaultConfig;
use lv_providers::sigv4::uri_encode;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

use crate::{excerpt, transport};

/// Sign in again this long before a login token's lease ends.
const RENEW_MARGIN: Duration = Duration::from_secs(60);

pub(crate) struct Vault {
    config: VaultConfig,
    /// A token from signing in, and when its lease ends (never, for a lease of 0).
    login: tokio::sync::Mutex<Option<(String, Option<Instant>)>>,
}

/// What Vault said was wrong, from its `errors` list.
fn vault_errors(body: &str) -> String {
    let listed = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v.get("errors")?.as_array().cloned())
        .map(|errors| errors.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", "))
        .filter(|e| !e.is_empty());
    listed.unwrap_or_else(|| excerpt(body))
}

impl Vault {
    pub(crate) fn new(config: VaultConfig) -> Self {
        Self { config, login: tokio::sync::Mutex::new(None) }
    }

    fn url(&self, path: &str) -> String {
        format!("{}/v1/{path}", self.config.address.trim_end_matches('/'))
    }

    fn request(&self, http: &reqwest::Client, method: Method, url: String) -> reqwest::RequestBuilder {
        let mut rb = http.request(method, url).header("x-vault-request", "true");
        if let Some(ns) = &self.config.namespace {
            rb = rb.header("x-vault-namespace", ns);
        }
        rb
    }

    async fn token(&self, http: &reqwest::Client) -> Result<String, String> {
        if let Some(token) = &self.config.token {
            return Ok(token.clone());
        }
        let mut login = self.login.lock().await;
        if let Some((token, ends)) = &*login
            && ends.is_none_or(|ends| ends > Instant::now() + RENEW_MARGIN)
        {
            return Ok(token.clone());
        }
        let (mount, body) = match (&self.config.approle, &self.config.kubernetes) {
            (Some(a), _) => (&a.mount, json!({"role_id": a.role_id, "secret_id": a.secret_id})),
            (None, Some(k)) => {
                let jwt = std::fs::read_to_string(&k.jwt_file)
                    .map_err(|e| format!("cannot read the service account token {}: {e}", k.jwt_file))?;
                (&k.mount, json!({"role": k.role, "jwt": jwt.trim()}))
            }
            (None, None) => return Err("no way to sign in to Vault is configured".into()),
        };
        let url = self.url(&format!("auth/{}/login", uri_encode(mount, true)));
        let resp = self.request(http, Method::POST, url).json(&body).send().await.map_err(transport)?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(format!("signing in to Vault failed ({status}): {}", vault_errors(&text)));
        }
        let v: Value = serde_json::from_str(&text).map_err(|_| "Vault's sign-in answer is not JSON".to_string())?;
        let token = v["auth"]["client_token"]
            .as_str()
            .ok_or_else(|| "Vault's sign-in answer has no auth.client_token".to_string())?
            .to_string();
        let lease = v["auth"]["lease_duration"].as_u64().unwrap_or(0);
        let ends = (lease > 0).then(|| Instant::now() + Duration::from_secs(lease));
        *login = Some((token.clone(), ends));
        Ok(token)
    }

    /// Sends a request with a token, signing in again once if a login token was refused: it may
    /// have been revoked before its lease ran out.
    async fn send(
        &self,
        http: &reqwest::Client,
        method: Method,
        url: String,
        body: Option<&Value>,
    ) -> Result<(StatusCode, String), String> {
        for attempt in 0..2 {
            let token = self.token(http).await?;
            let mut rb = self.request(http, method.clone(), url.clone()).header("x-vault-token", token);
            if let Some(body) = body {
                rb = rb.json(body);
            }
            let resp = rb.send().await.map_err(transport)?;
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            if status == StatusCode::FORBIDDEN && attempt == 0 && self.config.token.is_none() {
                *self.login.lock().await = None;
                continue;
            }
            return Ok((status, text));
        }
        unreachable!("the loop returns on its second pass")
    }

    fn path(&self, name: &str) -> String {
        let mount = uri_encode(&self.config.mount, true);
        let name = uri_encode(name, true);
        if self.config.kv_version == 1 { format!("{mount}/{name}") } else { format!("{mount}/data/{name}") }
    }

    /// The secret's fields, as JSON text.
    pub(crate) async fn read(
        &self,
        http: &reqwest::Client,
        name: &str,
        version: Option<&str>,
    ) -> Result<String, String> {
        let mut url = self.url(&self.path(name));
        if let Some(version) = version {
            if self.config.kv_version == 1 {
                return Err("version 1 of the key/value engine keeps no versions".into());
            }
            let number: u64 = version.parse().map_err(|_| "Vault versions are numbers".to_string())?;
            url.push_str(&format!("?version={number}"));
        }
        let (status, text) = self.send(http, Method::GET, url, None).await?;
        if status == StatusCode::NOT_FOUND {
            return Err("Vault has no such secret".into());
        }
        if !status.is_success() {
            return Err(format!("Vault answered {status}: {}", vault_errors(&text)));
        }
        let v: Value = serde_json::from_str(&text).map_err(|_| "Vault's answer is not JSON".to_string())?;
        let fields = if self.config.kv_version == 1 { &v["data"] } else { &v["data"]["data"] };
        if !fields.is_object() {
            // Version 2 answers a deleted or destroyed version with no data.
            return Err("Vault holds no data for this secret (deleted, or destroyed)".into());
        }
        Ok(fields.to_string())
    }

    /// Writes the secret as one field, `value`. With version 2 the earlier versions are kept.
    pub(crate) async fn write(&self, http: &reqwest::Client, name: &str, value: &str) -> Result<(), String> {
        let body =
            if self.config.kv_version == 1 { json!({"value": value}) } else { json!({"data": {"value": value}}) };
        let url = self.url(&self.path(name));
        let (status, text) = self.send(http, Method::POST, url, Some(&body)).await?;
        if status.is_success() { Ok(()) } else { Err(format!("Vault answered {status}: {}", vault_errors(&text))) }
    }
}
