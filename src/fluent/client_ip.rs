//! Client IP resolution behind trusted reverse proxies.

use crate::config::{ClientIpSource, HttpClientIpConfig, canonical_ip};
use axum::{
    extract::{ConnectInfo, FromRequestParts, OptionalFromRequestParts, Request},
    http::{HeaderMap, StatusCode, request::Parts},
    middleware::Next,
    response::Response,
};
use std::{
    convert::Infallible,
    net::{IpAddr, SocketAddr},
    sync::Arc,
};

/// The resolved client IP address (see `[http.client_ip]`).
///
/// Inserted by the client-IP middleware. Without it (e.g. a router served
/// without `into_make_service_with_connect_info`), the extractor falls back to
/// the TCP peer, and rejects with `500` when that is unavailable too; use
/// `Option<ClientIp>` to handle that case.
///
/// ```rust,ignore
/// async fn whoami(axum_conf::ClientIp(ip): axum_conf::ClientIp) -> String {
///     ip.to_string()
/// }
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ClientIp(pub IpAddr);

impl ClientIp {
    /// The resolved address from request extensions, else the TCP peer.
    fn from_extensions(extensions: &http::Extensions) -> Option<Self> {
        extensions.get::<ClientIp>().copied().or_else(|| {
            extensions
                .get::<ConnectInfo<SocketAddr>>()
                .map(|ConnectInfo(addr)| ClientIp(canonical_ip(addr.ip())))
        })
    }
}

impl<S: Send + Sync> FromRequestParts<S> for ClientIp {
    type Rejection = (StatusCode, &'static str);

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        Self::from_extensions(&parts.extensions).ok_or((
            StatusCode::INTERNAL_SERVER_ERROR,
            "client IP unavailable (no ConnectInfo)",
        ))
    }
}

impl<S: Send + Sync> OptionalFromRequestParts<S> for ClientIp {
    type Rejection = Infallible;

    async fn from_request_parts(
        parts: &mut Parts,
        _state: &S,
    ) -> Result<Option<Self>, Self::Rejection> {
        Ok(Self::from_extensions(&parts.extensions))
    }
}

/// Parses one forwarding-list entry: `1.2.3.4`, `1.2.3.4:80`, `[2001:db8::1]:80`,
/// `2001:db8::1`, optionally quoted.
fn parse_entry(entry: &str) -> Option<IpAddr> {
    let entry = entry.trim().trim_matches('"');
    if let Ok(ip) = entry.parse::<IpAddr>() {
        return Some(canonical_ip(ip));
    }
    if let Ok(addr) = entry.parse::<SocketAddr>() {
        return Some(canonical_ip(addr.ip()));
    }
    entry
        .strip_prefix('[')
        .and_then(|rest| rest.split_once(']'))
        .and_then(|(ip, _)| ip.parse::<IpAddr>().ok())
        .map(canonical_ip)
}

/// The `for=` values of every `Forwarded` element, in order. `None` when a
/// header is not valid UTF-8.
fn forwarded_for(headers: &HeaderMap) -> Option<Vec<String>> {
    let mut out = Vec::new();
    for value in headers.get_all(http::header::FORWARDED) {
        for element in value.to_str().ok()?.split(',') {
            let for_value = element.split(';').find_map(|pair| {
                let (key, value) = pair.split_once('=')?;
                key.trim()
                    .eq_ignore_ascii_case("for")
                    .then(|| value.trim().to_string())
            });
            // An element without `for=` breaks the chain: treat it as malformed.
            out.push(for_value.unwrap_or_default());
        }
    }
    Some(out)
}

/// The `X-Forwarded-For` entries across all header lines, in order.
fn x_forwarded_for(headers: &HeaderMap) -> Option<Vec<String>> {
    let mut out = Vec::new();
    for value in headers.get_all("x-forwarded-for") {
        out.extend(
            value
                .to_str()
                .ok()?
                .split(',')
                .map(|s| s.trim().to_string()),
        );
    }
    Some(out)
}

/// Resolves the client IP from the peer address and headers.
pub(crate) fn resolve(config: &HttpClientIpConfig, peer: IpAddr, headers: &HeaderMap) -> IpAddr {
    let peer = canonical_ip(peer);
    if config.source == ClientIpSource::Peer || !config.is_trusted(peer) {
        return peer;
    }
    let entries = match config.source {
        ClientIpSource::XRealIp => {
            return headers
                .get("x-real-ip")
                .and_then(|v| v.to_str().ok())
                .and_then(parse_entry)
                .unwrap_or(peer);
        }
        ClientIpSource::Forwarded => forwarded_for(headers),
        _ => x_forwarded_for(headers),
    };
    let Some(entries) = entries.filter(|e| !e.is_empty()) else {
        return peer;
    };

    // Walk right to left. The peer is the first trusted proxy; each trusted
    // entry skipped is one more hop.
    let mut candidate = peer;
    for (hops, entry) in (1..).zip(entries.iter().rev()) {
        let Some(ip) = parse_entry(entry) else {
            tracing::debug!("malformed forwarding header entry; using the peer address");
            return peer;
        };
        candidate = ip;
        if !config.is_trusted(ip) || hops >= config.max_hops {
            return ip;
        }
    }
    // Every entry was a trusted proxy: the left-most is the best we have.
    candidate
}

/// Middleware inserting [`ClientIp`] into the request extensions.
pub(crate) async fn client_ip_middleware(
    config: Arc<HttpClientIpConfig>,
    mut request: Request,
    next: Next,
) -> Response {
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(addr)| addr.ip());
    if let Some(peer) = peer {
        let ip = resolve(&config, peer, request.headers());
        request.extensions_mut().insert(ClientIp(ip));
    }
    next.run(request).await
}

impl<State> super::router::FluentRouter<State>
where
    State: Clone + Send + Sync + 'static,
{
    /// Resolves the client IP (`[http.client_ip]`) and inserts [`ClientIp`]
    /// into the request extensions, for handlers, the rate limiter, the
    /// allowed-hosts check, and the request span.
    ///
    /// Needs the TCP peer address (`into_make_service_with_connect_info`, which
    /// [`start`](Self::start) uses); without it nothing is inserted.
    #[must_use]
    pub fn setup_client_ip(mut self) -> Self {
        if !self.is_middleware_enabled(crate::HttpMiddleware::ClientIp) {
            return self;
        }
        let config = Arc::new(self.config.http.client_ip.clone());
        tracing::trace!(source = ?config.source, "ClientIp middleware enabled");
        self.inner = self
            .inner
            .layer(axum::middleware::from_fn(move |request, next| {
                client_ip_middleware(Arc::clone(&config), request, next)
            }));
        self
    }
}

/// Rate-limiter key: the resolved [`ClientIp`], else the TCP peer.
#[cfg(feature = "rate-limiting")]
#[derive(Debug, Clone, Copy)]
pub(crate) struct ClientIpKeyExtractor;

#[cfg(feature = "rate-limiting")]
impl tower_governor::key_extractor::KeyExtractor for ClientIpKeyExtractor {
    type Key = IpAddr;

    fn name(&self) -> &'static str {
        "client ip"
    }

    fn extract<T>(
        &self,
        req: &http::Request<T>,
    ) -> Result<Self::Key, tower_governor::GovernorError> {
        ClientIp::from_extensions(req.extensions())
            .map(|ClientIp(ip)| ip)
            .ok_or(tower_governor::GovernorError::UnableToExtractKey)
    }

    fn key_name(&self, key: &Self::Key) -> Option<String> {
        Some(key.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::HeaderValue;

    fn config(source: ClientIpSource, max_hops: usize) -> HttpClientIpConfig {
        HttpClientIpConfig {
            source,
            trusted_proxies: vec!["10.0.0.0/8".parse().unwrap(), "fd00::/8".parse().unwrap()],
            max_hops,
        }
    }

    fn headers(name: &str, values: &[&str]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for v in values {
            h.append(
                http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                HeaderValue::from_str(v).unwrap(),
            );
        }
        h
    }

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    const PROXY: &str = "10.0.0.5";

    #[test]
    fn peer_source_ignores_headers() {
        let c = config(ClientIpSource::Peer, 1);
        let h = headers("x-forwarded-for", &["1.2.3.4"]);
        assert_eq!(resolve(&c, ip(PROXY), &h), ip(PROXY));
    }

    #[test]
    fn untrusted_peer_headers_are_ignored() {
        let c = config(ClientIpSource::XForwardedFor, 2);
        let h = headers("x-forwarded-for", &["1.2.3.4"]);
        assert_eq!(resolve(&c, ip("8.8.8.8"), &h), ip("8.8.8.8"));
    }

    #[test]
    fn rightmost_untrusted_entry_is_the_client() {
        let c = config(ClientIpSource::XForwardedFor, 3);
        // The attacker-controlled left-most entry is never chosen.
        let h = headers("x-forwarded-for", &["6.6.6.6, 1.2.3.4, 10.0.0.9"]);
        assert_eq!(resolve(&c, ip(PROXY), &h), ip("1.2.3.4"));
    }

    #[test]
    fn multiple_header_lines_are_concatenated() {
        let c = config(ClientIpSource::XForwardedFor, 3);
        let h = headers("x-forwarded-for", &["6.6.6.6", "1.2.3.4, 10.0.0.9"]);
        assert_eq!(resolve(&c, ip(PROXY), &h), ip("1.2.3.4"));
    }

    #[test]
    fn max_hops_limits_the_walk() {
        // Peer is hop 1; with max_hops = 1 the right-most entry is taken even
        // though it is itself a trusted address.
        let c = config(ClientIpSource::XForwardedFor, 1);
        let h = headers("x-forwarded-for", &["1.2.3.4, 10.0.0.9"]);
        assert_eq!(resolve(&c, ip(PROXY), &h), ip("10.0.0.9"));
        let c = config(ClientIpSource::XForwardedFor, 2);
        assert_eq!(resolve(&c, ip(PROXY), &h), ip("1.2.3.4"));
    }

    #[test]
    fn all_trusted_falls_back_to_leftmost() {
        let c = config(ClientIpSource::XForwardedFor, 5);
        let h = headers("x-forwarded-for", &["10.1.1.1, 10.0.0.9"]);
        assert_eq!(resolve(&c, ip(PROXY), &h), ip("10.1.1.1"));
    }

    #[test]
    fn malformed_or_missing_header_falls_back_to_peer() {
        let c = config(ClientIpSource::XForwardedFor, 3);
        let h = headers("x-forwarded-for", &["1.2.3.4, garbage"]);
        assert_eq!(resolve(&c, ip(PROXY), &h), ip(PROXY));
        assert_eq!(resolve(&c, ip(PROXY), &HeaderMap::new()), ip(PROXY));
    }

    #[test]
    fn ports_brackets_and_ipv6() {
        let c = config(ClientIpSource::XForwardedFor, 3);
        let h = headers("x-forwarded-for", &["[2001:db8::1]:443, 10.0.0.9:80"]);
        assert_eq!(resolve(&c, ip("fd00::1"), &h), ip("2001:db8::1"));
        let h = headers("x-forwarded-for", &["1.2.3.4:5678"]);
        assert_eq!(resolve(&c, ip(PROXY), &h), ip("1.2.3.4"));
    }

    #[test]
    fn ipv4_mapped_peer_matches_ipv4_ranges() {
        let c = config(ClientIpSource::XForwardedFor, 1);
        let h = headers("x-forwarded-for", &["1.2.3.4"]);
        assert_eq!(resolve(&c, ip("::ffff:10.0.0.5"), &h), ip("1.2.3.4"));
    }

    #[test]
    fn forwarded_header() {
        let c = config(ClientIpSource::Forwarded, 3);
        let h = headers(
            "forwarded",
            &[r#"for=6.6.6.6, for="[2001:db8::1]:1234";proto=https, for=10.0.0.9"#],
        );
        assert_eq!(resolve(&c, ip(PROXY), &h), ip("2001:db8::1"));
        // Obfuscated identifiers are malformed: fall back to the peer.
        let h = headers("forwarded", &["for=_hidden"]);
        assert_eq!(resolve(&c, ip(PROXY), &h), ip(PROXY));
        // An element without for= is malformed too.
        let h = headers("forwarded", &["proto=https"]);
        assert_eq!(resolve(&c, ip(PROXY), &h), ip(PROXY));
    }

    #[test]
    fn x_real_ip_header() {
        let c = config(ClientIpSource::XRealIp, 1);
        let h = headers("x-real-ip", &["1.2.3.4"]);
        assert_eq!(resolve(&c, ip(PROXY), &h), ip("1.2.3.4"));
        assert_eq!(resolve(&c, ip("8.8.8.8"), &h), ip("8.8.8.8"));
        let h = headers("x-real-ip", &["nope"]);
        assert_eq!(resolve(&c, ip(PROXY), &h), ip(PROXY));
    }
}
