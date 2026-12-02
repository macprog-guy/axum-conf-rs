//! `allowed_hosts`: reject requests whose `Host` is not one of ours.

use crate::config::HttpClientIpConfig;
use axum::{
    extract::{ConnectInfo, Request},
    http::{HeaderMap, Uri, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use std::{net::SocketAddr, sync::Arc};

/// One `allowed_hosts` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HostPattern {
    /// An exact host name or IP literal (lower-case, no trailing dot).
    Exact(String),
    /// `*.example.com`: any subdomain of `example.com` (stored as `.example.com`),
    /// not the apex.
    Subdomains(String),
}

impl HostPattern {
    /// Parses an entry, or explains why it is invalid.
    pub(crate) fn parse(entry: &str) -> Result<Self, String> {
        let original = entry;
        let entry = entry.trim().trim_end_matches('.').to_ascii_lowercase();
        let (wildcard, name) = match entry.strip_prefix("*.") {
            Some(rest) => (true, rest.to_string()),
            None => (false, entry),
        };
        let ip_literal = name.parse::<std::net::IpAddr>().is_ok()
            || name
                .strip_prefix('[')
                .and_then(|n| n.strip_suffix(']'))
                .is_some_and(|n| n.parse::<std::net::Ipv6Addr>().is_ok());
        let valid_name = !name.is_empty()
            && name.split('.').all(|label| {
                !label.is_empty()
                    && label.len() <= 63
                    && label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            });
        match (wildcard, ip_literal, valid_name) {
            (false, true, _) => Ok(Self::Exact(name.trim_matches(['[', ']']).to_string())),
            (true, false, true) => Ok(Self::Subdomains(format!(".{name}"))),
            (false, false, true) => Ok(Self::Exact(name)),
            _ => Err(format!("invalid allowed_hosts entry \"{original}\"")),
        }
    }

    fn matches(&self, host: &str) -> bool {
        match self {
            Self::Exact(name) => host == name,
            Self::Subdomains(suffix) => {
                host.len() > suffix.len() && host.ends_with(suffix.as_str())
            }
        }
    }
}

/// Configuration for the allowed-hosts middleware.
pub(crate) struct AllowedHostsConfig {
    pub(crate) patterns: Vec<HostPattern>,
    /// Path prefixes never checked (probes, metrics on the main port, extra exemptions).
    pub(crate) exempt_paths: Vec<String>,
    /// Decides whether `X-Forwarded-Host` may be honoured (peer is a trusted proxy).
    pub(crate) client_ip: HttpClientIpConfig,
}

/// Normalizes a `Host` / authority value: strips the port and a trailing dot,
/// lower-cases, and unwraps an IPv6 literal.
fn normalize_host(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let host = if let Some(rest) = raw.strip_prefix('[') {
        rest.split_once(']')?.0
    } else {
        // At most one ':' (host:port); more means an invalid unbracketed IPv6.
        match raw.split_once(':') {
            Some((host, port)) if !port.contains(':') => host,
            Some(_) => return None,
            None => raw,
        }
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    (!host.is_empty()).then_some(host)
}

/// The host the client asked for.
fn requested_host(uri: &Uri, headers: &HeaderMap, trust_forwarded: bool) -> Option<String> {
    if trust_forwarded
        && let Some(forwarded) = headers
            .get("x-forwarded-host")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(',').next_back())
    {
        return normalize_host(forwarded);
    }
    if let Some(authority) = uri.authority() {
        return normalize_host(authority.as_str());
    }
    headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .and_then(normalize_host)
}

pub(crate) async fn allowed_hosts_middleware(
    config: Arc<AllowedHostsConfig>,
    request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path();
    if config
        .exempt_paths
        .iter()
        .any(|exempt| path.starts_with(exempt.as_str()))
    {
        return next.run(request).await;
    }

    let trust_forwarded = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .is_some_and(|ConnectInfo(peer)| config.client_ip.is_trusted(peer.ip()));
    let host = requested_host(request.uri(), request.headers(), trust_forwarded);

    if host
        .as_deref()
        .is_some_and(|h| config.patterns.iter().any(|p| p.matches(h)))
    {
        return next.run(request).await;
    }

    let shown: String = host
        .as_deref()
        .unwrap_or("<missing>")
        .chars()
        .take(255)
        .filter(|c| !c.is_control())
        .collect();
    tracing::warn!(host = %shown, "request rejected: host not in allowed_hosts");
    crate::Error::invalid_input("host not allowed").into_response()
}

impl<State> super::router::FluentRouter<State>
where
    State: Clone + Send + Sync + 'static,
{
    /// Rejects requests whose host is not in `[http] allowed_hosts` with `400`.
    /// A no-op when the list is empty (the default).
    ///
    /// The liveness, readiness, and main-port metrics routes, and
    /// `allowed_hosts_exempt_paths`, are never checked.
    #[must_use]
    pub fn setup_allowed_hosts(mut self) -> Self {
        let http = &self.config.http;
        if http.allowed_hosts.is_empty()
            || !self.is_middleware_enabled(crate::HttpMiddleware::AllowedHosts)
        {
            return self;
        }
        // Validated in `HttpConfig::validate`; skip anything unparsable defensively.
        let patterns: Vec<HostPattern> = http
            .allowed_hosts
            .iter()
            .filter_map(|h| HostPattern::parse(h).ok())
            .collect();
        let mut exempt_paths = vec![http.liveness_route.clone(), http.readiness_route.clone()];
        if http.metrics_bind_addr.is_none() {
            exempt_paths.push(http.metrics_route.clone());
        }
        exempt_paths.extend(http.allowed_hosts_exempt_paths.iter().cloned());
        tracing::trace!(hosts = ?http.allowed_hosts, "AllowedHosts middleware enabled");
        let config = Arc::new(AllowedHostsConfig {
            patterns,
            exempt_paths,
            client_ip: http.client_ip.clone(),
        });
        self.inner = self
            .inner
            .layer(axum::middleware::from_fn(move |request, next| {
                allowed_hosts_middleware(Arc::clone(&config), request, next)
            }));
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_patterns() {
        assert_eq!(
            HostPattern::parse("App.Example.com.").unwrap(),
            HostPattern::Exact("app.example.com".into())
        );
        assert_eq!(
            HostPattern::parse("*.example.com").unwrap(),
            HostPattern::Subdomains(".example.com".into())
        );
        assert_eq!(
            HostPattern::parse("10.0.0.1").unwrap(),
            HostPattern::Exact("10.0.0.1".into())
        );
        assert_eq!(
            HostPattern::parse("[::1]").unwrap(),
            HostPattern::Exact("::1".into())
        );
        for bad in ["", "*", "*.10.0.0.1", "exa mple.com", "a..b", "*.*.x"] {
            assert!(HostPattern::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn wildcard_matches_subdomains_only() {
        let p = HostPattern::parse("*.example.com").unwrap();
        assert!(p.matches("a.example.com"));
        assert!(p.matches("a.b.example.com"));
        assert!(!p.matches("example.com"));
        assert!(!p.matches("badexample.com"));
    }

    #[test]
    fn normalizes_hosts() {
        assert_eq!(normalize_host("Example.COM:8080").unwrap(), "example.com");
        assert_eq!(normalize_host("example.com.").unwrap(), "example.com");
        assert_eq!(normalize_host("[::1]:443").unwrap(), "::1");
        assert!(normalize_host("::1").is_none());
        assert!(normalize_host("").is_none());
    }
}
