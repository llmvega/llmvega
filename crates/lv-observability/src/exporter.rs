//! What every exporter offers, and how a failure is judged worth trying again.

use std::time::Duration;

use async_trait::async_trait;
use reqwest::StatusCode;

use crate::LogEvent;

/// How long one delivery may take.
pub(crate) const TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportError {
    /// Says what kind of failure, never a URL or a credential.
    pub message: String,
    /// Whether trying again later could help: a timeout or a server error could, a refusal of what
    /// was sent will not.
    pub retryable: bool,
}

impl std::fmt::Display for ExportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ExportError {}

impl ExportError {
    pub fn retryable(message: impl Into<String>) -> Self {
        Self { message: message.into(), retryable: true }
    }

    pub fn permanent(message: impl Into<String>) -> Self {
        Self { message: message.into(), retryable: false }
    }

    /// From an answer that was not a success. Too many requests, timeouts and server errors pass;
    /// any other refusal is about what was sent, and sending it again will not change it.
    pub(crate) fn from_status(kind: &str, status: StatusCode) -> Self {
        let message = format!("{kind}: answered with status {}", status.as_u16());
        let passing = status.is_server_error()
            || status == StatusCode::TOO_MANY_REQUESTS
            || status == StatusCode::REQUEST_TIMEOUT;
        Self { message, retryable: passing }
    }

    /// From a request that got no answer, which is always worth trying again. The error's own text
    /// is left out: it can carry the URL, and with it a token in the query.
    pub(crate) fn from_request(kind: &str, e: &reqwest::Error) -> Self {
        let what = if e.is_timeout() {
            "timed out"
        } else if e.is_connect() {
            "could not connect"
        } else {
            "failed"
        };
        Self::retryable(format!("{kind}: sending {what}"))
    }
}

/// Somewhere request logs go. Implementations send a batch whole or fail it whole; the delivery
/// around them retries, so they do not.
#[async_trait]
pub trait Exporter: Send + Sync {
    /// `webhook`, `otlp`, `s3`, `azure`, `langfuse`, `langsmith` or `datadog`.
    fn kind(&self) -> &'static str;

    async fn export(&self, events: &[LogEvent]) -> Result<(), ExportError>;
}

/// An HTTP client for exporters: bounded, and never following a redirect, which could take a
/// request to an address the destination was not allowed to name.
pub(crate) fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(TIMEOUT)
        .connect_timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("a client with these settings always builds")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_failures_that_could_pass_are_tried_again() {
        for passing in [500, 502, 503, 504, 429, 408] {
            assert!(ExportError::from_status("webhook", StatusCode::from_u16(passing).unwrap()).retryable, "{passing}");
        }
        for lasting in [400, 401, 403, 404, 413, 422, 301, 302] {
            assert!(
                !ExportError::from_status("webhook", StatusCode::from_u16(lasting).unwrap()).retryable,
                "{lasting}"
            );
        }
    }
}
