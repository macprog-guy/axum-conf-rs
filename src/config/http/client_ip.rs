//! Configuration for resolving the client IP behind reverse proxies.

use ipnet::IpNet;
use serde::Deserialize;

/// Where the client IP is read from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum ClientIpSource {
    /// The TCP peer address. Headers are ignored (the default).
    #[default]
    Peer,
    /// The `X-Forwarded-For` list, walked right to left through trusted proxies.
    XForwardedFor,
    /// The RFC 7239 `Forwarded` header's `for=` values, walked the same way.
    Forwarded,
    /// The `X-Real-IP` header, when the peer is a trusted proxy.
    XRealIp,
}

/// How the client IP is resolved (`[http.client_ip]`).
///
/// The resolved address is available to handlers as the
/// [`ClientIp`](crate::ClientIp) extractor, keys the per-IP rate limiter, and is
/// recorded as `client_ip` on the request span.
///
/// Forwarding headers are only consulted when the TCP peer is in
/// `trusted_proxies`. The address list is then walked **from the right**,
/// skipping trusted proxies (at most `max_hops` of them); the first untrusted
/// address is the client. The left-most entry is never trusted on its own,
/// since any client can send it. A missing or malformed header falls back to
/// the peer address.
///
/// ```toml
/// [http.client_ip]
/// source = "x-forwarded-for"            # or "forwarded", "x-real-ip", "peer" (default)
/// trusted_proxies = ["10.0.0.0/8", "fd00::/8"]
/// max_hops = 2
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[non_exhaustive]
pub struct HttpClientIpConfig {
    /// Where to read the client IP from. Defaults to [`ClientIpSource::Peer`].
    #[serde(default)]
    pub source: ClientIpSource,
    /// CIDR ranges of the reverse proxies whose forwarding headers are trusted.
    #[serde(default)]
    pub trusted_proxies: Vec<IpNet>,
    /// The most trusted proxies to skip in the forwarding list (default `1`).
    #[serde(default = "HttpClientIpConfig::default_max_hops")]
    pub max_hops: usize,
}

impl Default for HttpClientIpConfig {
    fn default() -> Self {
        Self {
            source: ClientIpSource::default(),
            trusted_proxies: Vec::new(),
            max_hops: Self::default_max_hops(),
        }
    }
}

impl HttpClientIpConfig {
    fn default_max_hops() -> usize {
        1
    }

    /// `true` when `ip` is one of the trusted proxies.
    #[must_use]
    pub fn is_trusted(&self, ip: std::net::IpAddr) -> bool {
        let ip = canonical(ip);
        self.trusted_proxies.iter().any(|net| net.contains(&ip))
    }

    /// Validates the configuration.
    ///
    /// # Errors
    ///
    /// When a header source is configured without any trusted proxy (it would
    /// never be used), or `max_hops` is zero.
    pub fn validate(&self) -> crate::Result<()> {
        if self.source != ClientIpSource::Peer && self.trusted_proxies.is_empty() {
            return Err(crate::Error::invalid_input(
                "[http.client_ip] reads a forwarding header but trusted_proxies is empty, so \
                 the header would never be trusted. Add the proxies' CIDR ranges.",
            ));
        }
        if self.max_hops == 0 {
            return Err(crate::Error::invalid_input(
                "[http.client_ip] max_hops must be at least 1.",
            ));
        }
        Ok(())
    }
}

/// Maps IPv4-mapped IPv6 addresses (`::ffff:a.b.c.d`) to plain IPv4, so
/// dual-stack listeners match IPv4 CIDR ranges.
#[must_use]
pub(crate) fn canonical(ip: std::net::IpAddr) -> std::net::IpAddr {
    match ip {
        std::net::IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map_or(std::net::IpAddr::V6(v6), std::net::IpAddr::V4),
        v4 => v4,
    }
}
