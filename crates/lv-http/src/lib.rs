//! HTTP plumbing shared by provider adapters.

pub mod event_stream;
pub mod outbound;
pub mod sse;

use std::time::Duration;

pub use event_stream::{EventStreamDecoder, EventStreamMessage};
pub use sse::{SseDecoder, SseEvent};

/// Builds the shared upstream client. Per-request timeouts are applied by the caller; this sets
/// connection-level behaviour only, and the guards on where it may connect ([`outbound`]).
pub fn build_client() -> reqwest::Result<reqwest::Client> {
    builder().build()
}

/// Builds a client like [`build_client`] that also trusts `ca_pem`'s certificates and presents
/// `identity_pem` (a certificate chain and its private key), for a provider behind mutual TLS.
pub fn build_client_with_tls(ca_pem: Option<&[u8]>, identity_pem: Option<&[u8]>) -> Result<reqwest::Client, String> {
    let mut b = builder();
    if let Some(pem) = ca_pem {
        let certs = reqwest::Certificate::from_pem_bundle(pem).map_err(|e| format!("the authority file: {e}"))?;
        if certs.is_empty() {
            return Err("the authority file holds no certificate".into());
        }
        for c in certs {
            b = b.add_root_certificate(c);
        }
    }
    if let Some(pem) = identity_pem {
        b = b.identity(reqwest::Identity::from_pem(pem).map_err(|e| format!("the client certificate or key: {e}"))?);
    }
    b.build().map_err(|e| e.to_string())
}

fn builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .pool_idle_timeout(Duration::from_secs(90))
        .pool_max_idle_per_host(256)
        .tcp_keepalive(Duration::from_secs(30))
        .user_agent(concat!("llmvega/", env!("CARGO_PKG_VERSION")))
        .dns_resolver(std::sync::Arc::new(outbound::GuardedResolver::new()))
        .redirect(outbound::redirect_policy())
}

/// Parses a `Retry-After` header given in seconds (HTTP-date values are ignored).
pub fn parse_retry_after(value: Option<&str>) -> Option<Duration> {
    let v = value?.trim();
    v.parse::<f64>().ok().filter(|s| *s >= 0.0).map(Duration::from_secs_f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_after_seconds() {
        assert_eq!(parse_retry_after(Some("2")), Some(Duration::from_secs(2)));
        assert_eq!(parse_retry_after(Some(" 0.5 ")), Some(Duration::from_millis(500)));
        assert_eq!(parse_retry_after(Some("Wed, 21 Oct 2015 07:28:00 GMT")), None);
        assert_eq!(parse_retry_after(None), None);
    }
}
