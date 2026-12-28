//! CyberArk Conjur, through its REST API. The gateway signs in with a host's API key and keeps the
//! access token, which Conjur makes last 8 minutes, for 5; a refused token is replaced once.

use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

use base64::Engine as _;
use lv_config::ConjurConfig;
use lv_providers::sigv4::uri_encode;
use reqwest::{Method, StatusCode};

use crate::{excerpt, transport};

const TOKEN_KEPT: Duration = Duration::from_secs(300);

pub(crate) struct Conjur {
    config: ConjurConfig,
    token: Mutex<Option<(String, Instant)>>,
    /// Held while signing in, so reads made together share one sign-in.
    signing_in: tokio::sync::Mutex<()>,
}

impl Conjur {
    pub(crate) fn new(config: ConjurConfig) -> Self {
        Self { config, token: Mutex::new(None), signing_in: tokio::sync::Mutex::new(()) }
    }

    fn kept(&self) -> Option<String> {
        let kept = self.token.lock().unwrap().clone();
        kept.filter(|(_, until)| Instant::now() < *until).map(|(token, _)| token)
    }

    fn base(&self) -> &str {
        self.config.url.trim_end_matches('/')
    }

    async fn sign_in(&self, http: &reqwest::Client) -> Result<String, String> {
        let url = format!(
            "{}/authn/{}/{}/authenticate",
            self.base(),
            uri_encode(&self.config.account, false),
            uri_encode(&self.config.login, false)
        );
        let resp = http
            .post(url)
            .header("accept-encoding", "base64")
            .body(self.config.api_key.clone())
            .send()
            .await
            .map_err(transport)?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if status == StatusCode::UNAUTHORIZED {
            return Err("Conjur refused the sign-in: check `login` and `api_key`".into());
        }
        if !status.is_success() {
            return Err(format!("Conjur answered {status} to the sign-in: {}", excerpt(&text)));
        }
        // Asked for in base64; an older Conjur may send the token's JSON as it is.
        let token = if text.trim_start().starts_with('{') {
            base64::engine::general_purpose::STANDARD.encode(text.trim())
        } else {
            text.trim().to_string()
        };
        *self.token.lock().unwrap() = Some((token.clone(), Instant::now() + TOKEN_KEPT));
        Ok(token)
    }

    async fn token(&self, http: &reqwest::Client) -> Result<String, String> {
        if let Some(token) = self.kept() {
            return Ok(token);
        }
        let _one_at_a_time = self.signing_in.lock().await;
        match self.kept() {
            Some(token) => Ok(token),
            None => self.sign_in(http).await,
        }
    }

    /// A fresh token after `refused` was turned down, unless another request already got one.
    async fn replace(&self, http: &reqwest::Client, refused: &str) -> Result<String, String> {
        let _one_at_a_time = self.signing_in.lock().await;
        match self.kept() {
            Some(token) if token != refused => Ok(token),
            _ => self.sign_in(http).await,
        }
    }

    async fn send(
        &self,
        http: &reqwest::Client,
        method: Method,
        url: &str,
        body: Option<&str>,
    ) -> Result<(StatusCode, String), String> {
        let mut token = self.token(http).await?;
        for attempt in 0..2 {
            let mut rb = http.request(method.clone(), url).header("authorization", format!("Token token=\"{token}\""));
            if let Some(body) = body {
                rb = rb.body(body.to_string());
            }
            let resp = rb.send().await.map_err(transport)?;
            let status = resp.status();
            if status == StatusCode::UNAUTHORIZED && attempt == 0 {
                token = self.replace(http, &token).await?;
                continue;
            }
            return Ok((status, resp.text().await.unwrap_or_default()));
        }
        Err("Conjur refused a fresh token".into())
    }

    fn variable_url(&self, name: &str) -> String {
        format!(
            "{}/secrets/{}/variable/{}",
            self.base(),
            uri_encode(&self.config.account, false),
            uri_encode(name, false)
        )
    }

    pub(crate) async fn read(
        &self,
        http: &reqwest::Client,
        name: &str,
        version: Option<&str>,
    ) -> Result<String, String> {
        let mut url = self.variable_url(name);
        if let Some(v) = version {
            if v.is_empty() || !v.chars().all(|c| c.is_ascii_digit()) {
                return Err("a Conjur version is a number".into());
            }
            url.push_str(&format!("?version={v}"));
        }
        let (status, text) = self.send(http, Method::GET, &url, None).await?;
        match status {
            s if s.is_success() => Ok(text),
            StatusCode::NOT_FOUND => Err("Conjur has no such variable (or version), or it has no value yet".into()),
            StatusCode::FORBIDDEN => Err("Conjur does not let this host read that variable".into()),
            s => Err(format!("Conjur answered {s}: {}", excerpt(&text))),
        }
    }

    /// Adds a value to a variable, which must already be declared in Conjur's policy.
    pub(crate) async fn write(&self, http: &reqwest::Client, name: &str, value: &str) -> Result<(), String> {
        let (status, text) = self.send(http, Method::POST, &self.variable_url(name), Some(value)).await?;
        match status {
            s if s.is_success() => Ok(()),
            StatusCode::NOT_FOUND => Err("Conjur has no such variable: declare it in a policy first".into()),
            StatusCode::FORBIDDEN => Err("Conjur does not let this host update that variable".into()),
            s => Err(format!("Conjur answered {s}: {}", excerpt(&text))),
        }
    }
}
