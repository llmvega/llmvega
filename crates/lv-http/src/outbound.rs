//! Guards on the gateway's calls to addresses that people give it (a deployment's `api_base`, an
//! MCP server, a search tool). The cloud metadata service answers anyone on the machine with the
//! machine's own credentials, so it is never called on someone else's behalf:
//!
//! - [`safe_url`] refuses an address that names it, as text, when the address is saved;
//! - [`GuardedResolver`] refuses, when connecting, a host name that resolves to it, which a check
//!   of the text cannot see (a name the person controls can resolve anywhere);
//! - [`redirect_policy`] follows a redirect only to the same host, and never to it, so neither a
//!   redirect nor a key sent in a header such as `x-api-key` goes anywhere else.
//!
//! What an organization sets up for itself (an MCP server, a search tool) is held to more: it must
//! be on the public internet, or in networks the instance's administrators allow ([`tenant_url`],
//! [`GuardedResolver::for_tenants`]), so an organization's administrator cannot reach the
//! gateway's own network through it.
//!
//! The gateway's own credentials still come from the metadata service: AWS and Azure call it by
//! address, which needs no name to be resolved, and Google by [`METADATA_NAMES`].

use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
};

/// Google's names for its metadata server, which the gateway resolves for its own credentials.
pub const METADATA_NAMES: &[&str] = &["metadata.google.internal", "metadata"];

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// Whether `ip` is the cloud metadata service, or one of the addresses it can be reached at:
/// IPv4 and IPv6 link-local addresses (169.254.169.254 on AWS, Azure, Google and others), AWS's
/// IPv6 endpoint `fd00:ec2::254`, and the unspecified address, which reaches the machine itself.
pub fn metadata_address(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => ip.is_link_local() || ip.is_unspecified(),
        IpAddr::V6(ip) => {
            let link_local = (ip.segments()[0] & 0xffc0) == 0xfe80;
            let aws = ip.segments()[0] == 0xfd00 && ip.segments()[1] == 0x0ec2;
            let mapped = ip.to_ipv4_mapped().is_some_and(|v4| v4.is_link_local() || v4.is_unspecified());
            link_local || aws || mapped || ip.is_unspecified()
        }
    }
}

/// Whether `ip` is not on the public internet: the metadata service ([`metadata_address`]),
/// loopback, private (10/8, 172.16/12, 192.168/16), shared (100.64/10), broadcast, multicast, or
/// IPv6 loopback, unique local (fc00::/7) and multicast addresses.
pub fn private_address(ip: IpAddr) -> bool {
    if metadata_address(ip) {
        return true;
    }
    match ip {
        IpAddr::V4(ip) => {
            let shared = ip.octets()[0] == 100 && (ip.octets()[1] & 0xc0) == 64;
            ip.is_loopback() || ip.is_private() || shared || ip.is_broadcast() || ip.is_multicast()
        }
        IpAddr::V6(ip) => {
            let unique_local = (ip.segments()[0] & 0xfe00) == 0xfc00;
            let mapped = ip.to_ipv4_mapped().is_some_and(|v4| private_address(IpAddr::V4(v4)));
            ip.is_loopback() || unique_local || ip.is_multicast() || mapped
        }
    }
}

/// Names that lead to the machine or its own network rather than the internet.
fn private_name(host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    metadata_name(&host)
        || host == "localhost"
        || [".localhost", ".local", ".internal", ".lan", ".home.arpa"].iter().any(|s| host.ends_with(s))
        || !host.contains('.')
}

fn metadata_name(host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    METADATA_NAMES.contains(&host.as_str())
}

/// Whether `url` is an address the gateway may call for someone: one that, as written, is not the
/// cloud metadata service. Where its name leads is checked when connecting ([`GuardedResolver`]).
pub fn safe_url(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else { return false };
    let Some(host) = parsed.host_str() else { return false };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    match host.parse::<IpAddr>() {
        Ok(ip) => !metadata_address(ip),
        Err(_) => !metadata_name(host),
    }
}

/// Private networks that an organization's services may reach besides the public internet, as the
/// instance's administrators allow (`server.tenant_networks`). Never the metadata service.
#[derive(Clone, Default)]
pub struct TenantNetworks(Option<Arc<dyn Fn(IpAddr) -> bool + Send + Sync>>);

impl TenantNetworks {
    /// Networks for which `contains` holds.
    pub fn new(contains: impl Fn(IpAddr) -> bool + Send + Sync + 'static) -> Self {
        Self(Some(Arc::new(contains)))
    }

    /// Whether an organization's service may connect to `ip`.
    pub fn allows(&self, ip: IpAddr) -> bool {
        if metadata_address(ip) {
            return false;
        }
        !private_address(ip) || self.0.as_ref().is_some_and(|contains| contains(ip))
    }
}

impl std::fmt::Debug for TenantNetworks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.is_some() { "TenantNetworks(some)" } else { "TenantNetworks(none)" })
    }
}

/// Whether an organization may set up a service at `url`: as written, on the public internet or
/// in `networks`. A name such as `localhost`, `*.internal` or one without a dot is refused unless
/// some networks are allowed, and where any name leads is checked when connecting
/// ([`GuardedResolver::for_tenants`]).
pub fn tenant_url(url: &str, networks: &TenantNetworks) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else { return false };
    let Some(host) = parsed.host_str() else { return false };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    match host.parse::<IpAddr>() {
        Ok(ip) => networks.allows(ip),
        Err(_) if networks.0.is_some() => !metadata_name(host),
        Err(_) => !private_name(host),
    }
}

/// Resolves `host`, leaving out the metadata service's addresses unless `host` is one of Google's
/// names for it, and for an organization's service every address its `networks` do not allow.
/// Fails when nothing is left.
pub async fn resolve_guarded(host: &str, tenant: Option<&TenantNetworks>) -> Result<Vec<SocketAddr>, BoxError> {
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, 0)).await?.collect();
    if let Some(networks) = tenant {
        let kept: Vec<SocketAddr> = addrs.into_iter().filter(|a| networks.allows(a.ip())).collect();
        if kept.is_empty() {
            return Err(format!(
                "`{host}` is not on the public internet or in `server.tenant_networks`, where an organization's services must be"
            )
            .into());
        }
        return Ok(kept);
    }
    if metadata_name(host) {
        return Ok(addrs);
    }
    let kept: Vec<SocketAddr> = addrs.into_iter().filter(|a| !metadata_address(a.ip())).collect();
    if kept.is_empty() {
        return Err(format!("`{host}` leads to the cloud metadata service, which the gateway does not call").into());
    }
    Ok(kept)
}

/// A resolver for the gateway's outbound clients ([`resolve_guarded`]).
#[derive(Debug, Clone, Default)]
pub struct GuardedResolver {
    tenant: Option<TenantNetworks>,
}

impl GuardedResolver {
    /// Refuses only the metadata service: for what the instance's administrators set up.
    pub fn new() -> Self {
        Self { tenant: None }
    }

    /// Refuses everything not on the public internet or in `networks`: for what an organization
    /// sets up.
    pub fn for_tenants(networks: TenantNetworks) -> Self {
        Self { tenant: Some(networks) }
    }
}

impl reqwest::dns::Resolve for GuardedResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_string();
        let tenant = self.tenant.clone();
        Box::pin(async move {
            let addrs = resolve_guarded(&host, tenant.as_ref()).await?;
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// Whether a redirect from `from` to `to` may be followed: to the same scheme, host and port, and
/// not to the metadata service.
pub fn redirect_allowed(from: &reqwest::Url, to: &reqwest::Url) -> bool {
    from.scheme() == to.scheme()
        && from.host_str() == to.host_str()
        && from.port_or_known_default() == to.port_or_known_default()
        && safe_url(to.as_str())
}

/// Follows up to 10 redirects, each to the same host ([`redirect_allowed`]).
pub fn redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        let from = attempt.previous().last().cloned();
        if attempt.previous().len() > 10 {
            return attempt.error("too many redirects");
        }
        match from {
            Some(from) if !redirect_allowed(&from, attempt.url()) => attempt.stop(),
            _ => attempt.follow(),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_metadata_service_is_refused_by_address_and_by_name() {
        for url in [
            "http://169.254.169.254/latest/meta-data/",
            "http://169.254.170.2/v2/credentials",
            "http://[fd00:ec2::254]/",
            "http://[fe80::1]/",
            "http://[::ffff:169.254.169.254]/",
            "http://0.0.0.0:8080/",
            "http://[::]/",
            "http://metadata.google.internal/computeMetadata/v1/",
            "http://METADATA.google.internal./",
            "http://metadata/",
            "not a url",
        ] {
            assert!(!safe_url(url), "{url}");
        }
        for url in ["https://api.openai.com/v1", "http://127.0.0.1:11434", "http://10.0.0.5/v1", "http://[::1]:8000/"] {
            assert!(safe_url(url), "{url}");
        }
    }

    #[tokio::test]
    async fn names_are_checked_where_they_lead() {
        // `localhost` leads to the machine's loopback, which is allowed.
        assert!(!resolve_guarded("localhost", None).await.unwrap().is_empty());
        // An address written as a name resolves to itself, and is refused.
        let refused = resolve_guarded("169.254.169.254", None).await.unwrap_err().to_string();
        assert!(refused.contains("metadata service"), "{refused}");
        // For an organization's services, the loopback is refused too.
        let none = TenantNetworks::default();
        let refused = resolve_guarded("localhost", Some(&none)).await.unwrap_err().to_string();
        assert!(refused.contains("public internet"), "{refused}");
        assert!(resolve_guarded("10.1.2.3", Some(&none)).await.is_err());
        // Unless the instance allows that network; the metadata service never.
        let loopback = TenantNetworks::new(|ip| ip.is_loopback());
        assert!(resolve_guarded("localhost", Some(&loopback)).await.is_ok());
        let everything = TenantNetworks::new(|_| true);
        assert!(resolve_guarded("169.254.169.254", Some(&everything)).await.is_err());
    }

    #[test]
    fn an_organizations_services_must_be_public() {
        for url in [
            "http://127.0.0.1:4000/",
            "http://localhost/",
            "http://api.localhost/",
            "http://10.0.0.5/",
            "http://172.20.1.1/",
            "http://192.168.1.10/",
            "http://100.64.0.1/",
            "http://[::1]/",
            "http://[fd12::1]/",
            "http://[::ffff:10.0.0.1]/",
            "http://searx.internal/",
            "http://printer.local/",
            "http://redis:6379/",
            "http://169.254.169.254/",
        ] {
            assert!(!tenant_url(url, &TenantNetworks::default()), "{url}");
        }
        for url in ["https://api.search.example.com/", "https://8.8.8.8/", "https://[2606:4700::1111]/"] {
            assert!(tenant_url(url, &TenantNetworks::default()), "{url}");
        }
        // With a network allowed: its addresses, and names (checked where they lead when connecting).
        let ten = TenantNetworks::new(|ip| matches!(ip, IpAddr::V4(v4) if v4.octets()[0] == 10));
        assert!(tenant_url("http://10.0.0.5/", &ten));
        assert!(tenant_url("http://mcp.corp.internal/", &ten));
        assert!(!tenant_url("http://192.168.1.10/", &ten));
        assert!(!tenant_url("http://metadata.google.internal/", &ten));
        assert!(!tenant_url("http://169.254.169.254/", &TenantNetworks::new(|_| true)));
    }

    #[test]
    fn redirects_stay_on_the_same_host() {
        let u = |s: &str| reqwest::Url::parse(s).unwrap();
        assert!(redirect_allowed(&u("https://a.example/v1/x"), &u("https://a.example/v1/y")));
        assert!(!redirect_allowed(&u("https://a.example/v1"), &u("https://b.example/v1")));
        assert!(!redirect_allowed(&u("https://a.example/v1"), &u("http://a.example/v1")));
        assert!(!redirect_allowed(&u("https://a.example/"), &u("https://a.example:8443/")));
        assert!(!redirect_allowed(&u("http://169.254.169.254/"), &u("http://169.254.169.254/x")));
    }
}
