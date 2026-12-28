//! Azure Key Vault. Signs in to Microsoft Entra ID with a client secret when one is given, and
//! otherwise with the managed identity of the machine (App Service's identity endpoint, or the
//! instance metadata service).

use std::time::Duration;

use lv_config::AzureKeyVaultConfig;
use lv_providers::{
    auth::{Resolved, TokenCache},
    sigv4::uri_encode,
};
use lv_types::{ErrorKind, LvError};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

use crate::{excerpt, transport};

const API_VERSION: &str = "7.4";

pub(crate) struct Azure {
    config: AzureKeyVaultConfig,
    tokens: TokenCache,
}

fn azure_error(body: &str) -> String {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v["error"]["message"].as_str().or(v["error_description"].as_str()).map(String::from))
        .unwrap_or_else(|| excerpt(body))
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// Seconds as a number or as text, which the identity endpoints both use.
fn seconds(v: &Value) -> Option<u64> {
    v.as_u64().or_else(|| v.as_str()?.parse().ok())
}

/// The audience tokens are for: the vault's cloud, from its address (`my.vault.azure.net` is in
/// `https://vault.azure.net`; sovereign clouds have their own).
fn resource_of(vault_url: &str) -> String {
    let host = vault_url.split("://").nth(1).unwrap_or(vault_url).split(['/', ':']).next().unwrap_or_default();
    match host.split_once('.') {
        Some((_, cloud)) if cloud.starts_with("vault.") => format!("https://{cloud}"),
        _ => "https://vault.azure.net".into(),
    }
}

fn failed(message: String) -> LvError {
    LvError::new(ErrorKind::Authentication, message)
}

impl Azure {
    pub(crate) fn new(config: AzureKeyVaultConfig) -> Self {
        Self { config, tokens: TokenCache::default() }
    }

    fn credential(&self, name: &str, variable: &str) -> Option<String> {
        self.config.credentials.get(name).cloned().filter(|v| !v.is_empty()).or_else(|| env(variable))
    }

    async fn fetch_token(&self, http: &reqwest::Client, resource: &str) -> Result<(Resolved, Duration), LvError> {
        let secret = (
            self.credential("azure_tenant_id", "AZURE_TENANT_ID"),
            self.credential("azure_client_id", "AZURE_CLIENT_ID"),
            self.credential("azure_client_secret", "AZURE_CLIENT_SECRET"),
        );
        let resp = if let (Some(tenant), Some(client_id), Some(client_secret)) = secret {
            let authority = self
                .credential("azure_authority_host", "AZURE_AUTHORITY_HOST")
                .unwrap_or_else(|| "https://login.microsoftonline.com".into());
            let url = format!("{}/{}/oauth2/v2.0/token", authority.trim_end_matches('/'), uri_encode(&tenant, false));
            let scope = format!("{resource}/.default");
            http.post(url)
                .form(&[
                    ("grant_type", "client_credentials"),
                    ("client_id", &client_id),
                    ("client_secret", &client_secret),
                    ("scope", &scope),
                ])
                .send()
                .await
        } else {
            let client_id = self.credential("azure_managed_identity_client_id", "AZURE_CLIENT_ID");
            match (env("IDENTITY_ENDPOINT"), env("IDENTITY_HEADER")) {
                // App Service and Container Apps.
                (Some(endpoint), Some(header)) => {
                    let mut query = vec![("api-version", "2019-08-01"), ("resource", resource)];
                    if let Some(id) = &client_id {
                        query.push(("client_id", id));
                    }
                    http.get(endpoint).query(&query).header("x-identity-header", header).send().await
                }
                _ => {
                    let base = self
                        .credential("azure_imds_endpoint", "AZURE_IMDS_ENDPOINT")
                        .unwrap_or_else(|| "http://169.254.169.254".into());
                    let url = format!("{}/metadata/identity/oauth2/token", base.trim_end_matches('/'));
                    let mut query = vec![("api-version", "2018-02-01"), ("resource", resource)];
                    if let Some(id) = &client_id {
                        query.push(("client_id", id));
                    }
                    http.get(url).query(&query).header("metadata", "true").send().await
                }
            }
        };
        let resp = resp.map_err(|e| {
            failed(format!(
                "cannot get an Entra ID token (give a client secret, or run with a managed identity): {}",
                transport(e)
            ))
        })?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(failed(format!("Entra ID refused a token ({status}): {}", azure_error(&text))));
        }
        let v: Value = serde_json::from_str(&text).map_err(|_| failed("Entra ID's answer is not JSON".into()))?;
        let token = v["access_token"].as_str().ok_or_else(|| failed("Entra ID's answer has no access_token".into()))?;
        let lifetime = seconds(&v["expires_in"]).unwrap_or(3600);
        Ok((Resolved::from([("access_token".to_string(), token.to_string())]), Duration::from_secs(lifetime)))
    }

    async fn token(&self, http: &reqwest::Client) -> Result<String, String> {
        let resource = resource_of(&self.config.vault_url);
        let resolved =
            self.tokens.get_or_fetch(&resource, || self.fetch_token(http, &resource)).await.map_err(|e| e.message)?;
        resolved.get("access_token").cloned().ok_or_else(|| "no access token".to_string())
    }

    fn url(&self, name: &str, version: Option<&str>) -> String {
        let mut url = format!("{}/secrets/{}", self.config.vault_url.trim_end_matches('/'), uri_encode(name, false));
        if let Some(version) = version {
            url.push('/');
            url.push_str(&uri_encode(version, false));
        }
        format!("{url}?api-version={API_VERSION}")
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
        let (status, text) = self.send(http, Method::GET, self.url(name, version), None).await?;
        if status == StatusCode::NOT_FOUND {
            return Err("Key Vault has no such secret (or version)".into());
        }
        if !status.is_success() {
            return Err(format!("Key Vault answered {status}: {}", azure_error(&text)));
        }
        let v: Value = serde_json::from_str(&text).map_err(|_| "Key Vault's answer is not JSON".to_string())?;
        v["value"].as_str().map(String::from).ok_or_else(|| "Key Vault's answer holds no value".to_string())
    }

    /// A new version of the secret, which also creates it.
    pub(crate) async fn write(&self, http: &reqwest::Client, name: &str, value: &str) -> Result<(), String> {
        let body = json!({"value": value});
        let (status, text) = self.send(http, Method::PUT, self.url(name, None), Some(&body)).await?;
        if status.is_success() { Ok(()) } else { Err(format!("Key Vault answered {status}: {}", azure_error(&text))) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_for_the_vaults_own_cloud() {
        assert_eq!(resource_of("https://my-vault.vault.azure.net"), "https://vault.azure.net");
        assert_eq!(resource_of("https://cn-vault.vault.azure.cn/"), "https://vault.azure.cn");
        assert_eq!(resource_of("https://gov.vault.usgovcloudapi.net"), "https://vault.usgovcloudapi.net");
        assert_eq!(resource_of("http://127.0.0.1:8080"), "https://vault.azure.net");
    }
}
