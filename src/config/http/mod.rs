#[cfg(feature = "basic-auth")]
mod basic_auth;
#[cfg(feature = "circuit-breaker")]
mod circuit_breaker;
mod client_ip;
mod cors;
mod dedup;
mod identity;
mod metrics;
mod middleware;
#[cfg(feature = "keycloak")]
mod oidc;
mod proxy_oidc;
mod role_extractors;
mod staticdir;

#[cfg(feature = "basic-auth")]
pub use basic_auth::{BasicAuthApiKey, BasicAuthMode, BasicAuthUser, HttpBasicAuthConfig};
#[cfg(feature = "circuit-breaker")]
pub use circuit_breaker::{CircuitBreakerConfig, CircuitBreakerTargetConfig};
pub(crate) use client_ip::canonical as canonical_ip;
pub use client_ip::{ClientIpSource, HttpClientIpConfig};
pub use cors::{CorsHeader, CorsMethod, HttpCorsConfig};
pub use dedup::HttpDeduplicationConfig;
pub use identity::{AuthMethod, AuthenticatedIdentity, SharedIdentity};
pub use metrics::{MetricBucketsConfig, MetricMatch};
pub use middleware::{HttpMiddleware, HttpMiddlewareConfig};
#[cfg(feature = "keycloak")]
pub use oidc::{AuthRoutes, HttpOidcConfig};
pub use proxy_oidc::HttpProxyOidcConfig;
pub use role_extractors::{AllRoles, AnyRole, ApplicationRole, ApplicationRoles, WithRole};
pub use staticdir::{StaticDirConfig, StaticDirRoute};

use {crate::Result, serde::Deserialize, std::fmt, std::time::Duration};

#[cfg(feature = "session")]
use crate::utils::Sensitive;

/// X-Frame-Options header value configuration.
///
/// This enum is used for configuration parsing. When the `security-headers` feature
/// is enabled, it will be converted to the actual `axum_helmet::XFrameOptions` value.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "UPPERCASE")]
pub enum XFrameOptions {
    /// Prevents the page from being displayed in a frame
    #[default]
    Deny,
    /// Allows the page to be displayed in a frame on the same origin
    SameOrigin,
    /// Allows the page to be displayed in a frame on the specified origin
    #[serde(rename = "ALLOW-FROM")]
    AllowFrom(String),
}

impl fmt::Display for XFrameOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            XFrameOptions::Deny => write!(f, "DENY"),
            XFrameOptions::SameOrigin => write!(f, "SAMEORIGIN"),
            XFrameOptions::AllowFrom(url) => write!(f, "ALLOW-FROM {}", url),
        }
    }
}

/// `SameSite` attribute for the session cookie.
///
/// Controls when the browser attaches the session cookie to cross-site requests.
/// Defaults to `Strict`, the most CSRF-resistant option.
///
/// In TOML configuration:
/// ```toml
/// [http]
/// session_same_site = "strict"  # or "lax" / "none"
/// ```
#[cfg(feature = "session")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum SameSiteConfig {
    /// Cookie sent only for same-site requests (most CSRF-resistant).
    #[default]
    Strict,
    /// Cookie sent for same-site requests and top-level cross-site navigations.
    Lax,
    /// Cookie sent for all requests, including cross-site (requires `Secure`).
    None,
}

/// Backend used to persist sessions.
///
/// The default in-memory store is per-process and therefore unsuitable for
/// multi-replica deployments (each replica would have its own sessions). Use
/// `Postgres` or `Redis` for those, or supply a custom store via
/// [`FluentRouter::with_session_store`](crate::FluentRouter::with_session_store).
///
/// In TOML:
/// ```toml
/// [http.session_store]
/// type = "memory"                       # default
/// # type = "postgres"                   # requires the `session-postgres` feature; reuses [database]
/// # type = "redis"                      # requires the `session-redis` feature
/// # url  = "redis://127.0.0.1:6379"
/// ```
#[cfg(feature = "session")]
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(tag = "type", rename_all = "lowercase")]
#[non_exhaustive]
pub enum SessionStoreConfig {
    /// In-memory store (per-process). Zero-config; for local dev / single replica.
    #[default]
    Memory,
    /// PostgreSQL-backed store reusing the configured `[database]` pool.
    /// Requires the `session-postgres` feature.
    #[cfg(feature = "session-postgres")]
    Postgres,
    /// Redis-backed store. Requires the `session-redis` feature.
    #[cfg(feature = "session-redis")]
    Redis {
        /// Redis connection URL, e.g. `redis://127.0.0.1:6379`.
        url: String,
    },
}

#[cfg(feature = "session")]
impl SessionStoreConfig {
    /// Whether this store persists records **outside** the process (Postgres or
    /// Redis), and therefore needs a signing key for tamper-evident HMAC tagging.
    /// The in-memory store keeps records in-process, so it needs no key.
    #[must_use]
    pub(crate) fn is_external(&self) -> bool {
        match self {
            SessionStoreConfig::Memory => false,
            #[cfg(feature = "session-postgres")]
            SessionStoreConfig::Postgres => true,
            #[cfg(feature = "session-redis")]
            SessionStoreConfig::Redis { .. } => true,
        }
    }
}

///
/// Configuration for the HTTP server
///
/// This configuration includes many settings that control the behavior
/// of the HTTP server, including binding address and port, request limits,
/// timeouts, and specific route paths.
///
#[derive(Debug, Clone, Deserialize)]
pub struct HttpConfig {
    /// IP address to bind the HTTP server to.
    /// The default `bind_addr` is "0.0.0.0" (all interfaces), so the service is
    /// reachable by Kubernetes health probes and other pods. Use "127.0.0.1" for
    /// local-only development.
    #[serde(default = "HttpConfig::default_bind_addr")]
    pub bind_addr: String,

    /// Port to bind the HTTP server to
    /// The default `bind_port` is 3000.
    #[serde(default = "HttpConfig::default_bind_port")]
    pub bind_port: u16,

    /// Maximum number of concurrent requests to handle.
    /// If the number of concurrent requests exceeds this number, new requests
    /// will be rejected with a 503 Service Unavailable response.
    /// By default `max_concurrent_requests` is set to 4096.
    #[serde(default = "HttpConfig::default_max_concurrent_requests")]
    pub max_concurrent_requests: u32,

    /// Maximum number of request per second (per IP address).
    /// If the rate is exceeded, new requests to the server will be rejected
    /// with a 429 Too Many Requests. The default is 100 requests per second.
    #[serde(default = "HttpConfig::default_max_requests_per_sec")]
    pub max_requests_per_sec: u32,

    /// Maximum allowed time for a request to complete before timing out.
    /// If a request takes longer than this it will be aborted with a 408
    /// Request Timeout response. Too many such responses in a short time
    /// interval will make the server unavailable during a readiness check.
    /// By default `request_timeout` is 60 seconds. Set to an empty/unset value
    /// in TOML to disable, or configure a different duration (e.g. "30s").
    #[serde(
        default = "HttpConfig::default_request_timeout",
        with = "humantime_serde"
    )]
    pub request_timeout: Option<Duration>,

    /// Maximum payload size in bytes for incoming HTTP requests.
    /// Requests with payloads larger than this will be rejected with
    /// a 413 Payload Too Large response.
    /// By default `max_payload_size_bytes` is set to 32KiB.
    pub max_payload_size_bytes: byte_unit::Byte,

    /// Whether or not to support gzip/brotli/deflate/zstd request and
    /// response compression. By default compression is disabled.
    #[serde(default)]
    pub support_compression: bool,

    /// Whether or not to expose Prometheus metrics endpoint.
    /// By default `with_metrics` is set to true.
    #[serde(default = "HttpConfig::default_with_metrics")]
    pub with_metrics: bool,

    /// Whether or not to trim trailing slashes from the request path.
    /// By default `trim_trailing_slash` is set to true.
    #[serde(default = "HttpConfig::default_trim_trailing_slash")]
    pub trim_trailing_slash: bool,

    /// Route for liveness checks.
    /// By default `liveness` is "/live".
    #[serde(default = "HttpConfig::default_liveness_route")]
    pub liveness_route: String,

    /// Route for readiness checks.
    /// The readiness check will return a 429 Too Many Requests when unable
    /// to handle the load. By default `readiness` is set to "/ready".
    #[serde(default = "HttpConfig::default_readiness_route")]
    pub readiness_route: String,

    /// Whether the readiness probe checks the database.
    ///
    /// When `true` (the default) and the `postgres` feature is enabled, `/ready`
    /// runs `SELECT 1` against the pool and, with `circuit-breaker`, also fails
    /// fast while the `"database"` circuit breaker is open. Set to `false` to skip
    /// both, so readiness reflects only the application check registered with
    /// [`FluentRouter::with_readiness_check`](crate::FluentRouter::with_readiness_check)
    /// (or just "the process is up" when none is registered).
    ///
    /// This only affects the readiness probe: the `"database"` circuit breaker
    /// keeps protecting real queries. Has no effect without the `postgres` feature.
    #[serde(default = "HttpConfig::default_true")]
    pub readiness_check_database: bool,

    /// Route for metrics.
    /// Our Kubernetes infrastructure can scrape this endpoint for
    /// Prometheus metrics. By default `metrics` is set to "/metrics".
    #[serde(default = "HttpConfig::default_metrics_route")]
    pub metrics_route: String,

    /// Whether to set the X-Content-Type-Options header to "nosniff".
    /// By default `x_content_type_nosniff` is set to true.
    #[serde(default = "HttpConfig::default_x_content_type_nosniff")]
    pub x_content_type_nosniff: bool,

    /// Whether to set the X-Frame-Options header to "DENY", "SAMEORIGIN" or a URI.
    /// By default `x_frame_options` is set to "DENY".
    #[serde(default = "HttpConfig::default_x_frame_options")]
    pub x_frame_options: HttpXFrameConfig,

    /// HSTS `max-age` in seconds. When set, a `Strict-Transport-Security`
    /// response header is emitted. Default: unset (disabled). Enable only when
    /// the service is served over HTTPS (directly or via a TLS-terminating proxy).
    #[serde(default)]
    pub hsts_max_age: Option<u64>,

    /// Append `includeSubDomains` to the HSTS header. Defaults to `true`.
    #[serde(default = "HttpConfig::default_true")]
    pub hsts_include_subdomains: bool,

    /// `Content-Security-Policy` response header value. When set, it is emitted
    /// verbatim. Default: unset (no CSP header).
    #[serde(default)]
    pub content_security_policy: Option<String>,

    /// Configuration for serving static files.
    #[serde(default)]
    pub directories: Vec<StaticDirConfig>,

    /// Whether the session cookie carries the `Secure` attribute (HTTPS-only).
    /// By default `session_secure_cookie` is `true`. Set to `false` only for
    /// local plain-HTTP development; doing so allows the cookie to be sent over
    /// unencrypted connections.
    #[cfg(feature = "session")]
    #[serde(default = "HttpConfig::default_session_secure_cookie")]
    pub session_secure_cookie: bool,

    /// `SameSite` attribute for the session cookie.
    /// By default `session_same_site` is `Strict`.
    #[cfg(feature = "session")]
    #[serde(default)]
    pub session_same_site: SameSiteConfig,

    /// Session store backend. Defaults to in-memory (per-process). Use
    /// `[http.session_store] type = "postgres"|"redis"` for multi-replica
    /// deployments.
    #[cfg(feature = "session")]
    #[serde(default)]
    pub session_store: SessionStoreConfig,

    /// Secret used to HMAC-tag session records stored in an **external** backend
    /// (Postgres/Redis), so a tampered or forged record is rejected on load.
    ///
    /// **Required** when `session_store` is `postgres` or `redis`; the value must
    /// be stable across replicas/restarts (a random per-process key would reject
    /// other replicas' sessions). It is ignored for the in-memory store, whose
    /// records never leave the process. Supports `{{ ENV_VAR }}` substitution and
    /// must be at least 32 bytes.
    #[cfg(feature = "session")]
    #[serde(default)]
    pub session_signing_key: Option<Sensitive<String>>,

    /// Inactivity expiry of a session (default `1h`). This is the session
    /// layer's default and the expiry an OIDC session gets once login completes.
    #[cfg(feature = "session")]
    #[serde(default = "HttpConfig::default_session_ttl", with = "humantime_serde")]
    pub session_ttl: Duration,

    /// Inactivity expiry of the **anonymous** session the OIDC login route
    /// creates to hold its PKCE verifier, CSRF state, nonce, and return URL
    /// (default `10m`, long enough for a login round-trip). A visitor who never
    /// completes the login leaves a record that expires this soon. Must not
    /// exceed `session_ttl`.
    #[cfg(feature = "session")]
    #[serde(
        default = "HttpConfig::default_session_anonymous_ttl",
        with = "humantime_serde"
    )]
    pub session_anonymous_ttl: Duration,

    /// Cap on **anonymous** records in the in-memory session store (records
    /// without the authenticated marker, see [`crate::session`]). When the cap is
    /// reached, the anonymous record closest to expiry is evicted; authenticated
    /// records are never evicted. `0` = unlimited.
    ///
    /// Default: `10000` when the OIDC auth code flow is enabled, otherwise
    /// unlimited (without OIDC every session is "anonymous", e.g. a shopping
    /// cart, and must not be evicted). Ignored by the Postgres and Redis stores,
    /// which expire records by their TTL.
    #[cfg(feature = "session")]
    #[serde(default)]
    pub session_max_anonymous: Option<usize>,

    /// OIDC authentication configuration.
    /// Only included if the "keycloak" feature is enabled.
    /// When None, OIDC authentication is disabled.
    #[cfg(feature = "keycloak")]
    #[serde(default)]
    pub oidc: Option<HttpOidcConfig>,

    /// Basic Auth / API Key configuration.
    /// Only included if the "basic-auth" feature is enabled.
    /// When None, basic authentication is disabled.
    #[cfg(feature = "basic-auth")]
    #[serde(default)]
    pub basic_auth: Option<HttpBasicAuthConfig>,

    /// Basic Auth / API Key credentials that secure ONLY `metrics_route`,
    /// independent of [`basic_auth`](Self::basic_auth) / [`oidc`](Self::oidc).
    /// When `None` (the default), `/metrics` keeps today's behavior:
    /// registered plainly, not wrapped by any auth layer.
    #[cfg(feature = "basic-auth")]
    #[serde(default)]
    pub metrics_basic_auth: Option<HttpBasicAuthConfig>,

    /// Proxy OIDC configuration for reverse-proxy-based authentication.
    /// When present, the middleware reads identity from proxy-set HTTP headers.
    #[serde(default)]
    pub proxy_oidc: Option<HttpProxyOidcConfig>,

    /// CORS configuration. If not present defaults to permissive CORS.
    pub cors: Option<HttpCorsConfig>,

    /// Per-metric Prometheus histogram bucket overrides. Each entry turns a
    /// metric recorded through the global `metrics` facade into a true bucketed
    /// histogram (`_bucket{le=…}`) instead of the default summary rendering.
    /// Empty (the default) ⇒ no change vs. the built-in metrics behavior.
    #[serde(default)]
    pub metrics_buckets: Vec<MetricBucketsConfig>,

    /// Default buckets for every histogram recorded through the `metrics` facade
    /// that has no `metrics_buckets` entry, so it renders as a true histogram
    /// (`_bucket{le=…}`) rather than a summary.
    ///
    /// `None` (the default) uses [`HttpConfig::DEFAULT_METRICS_BUCKETS`], a
    /// general-purpose latency set in seconds. `[]` opts out: such histograms
    /// render as summaries, as before 0.9. The built-in response-body-size
    /// histogram gets byte-scale buckets whenever default buckets are on.
    #[serde(default)]
    pub metrics_default_buckets: Option<Vec<f64>>,

    /// Serve `metrics_route` on a separate listener (e.g. `"0.0.0.0:9090"`)
    /// instead of the main port. The main port then answers `404` for it, so the
    /// scrape endpoint can be restricted to the monitoring network (for example
    /// with a Kubernetes `NetworkPolicy`). `metrics_basic_auth` still applies.
    /// `None` (the default) serves it on the main port.
    #[serde(default)]
    pub metrics_bind_addr: Option<String>,

    /// Global constant labels added to every exported Prometheus series.
    /// Empty (the default) ⇒ no extra labels. Useful for tagging all series with
    /// e.g. `service = "my-app"`.
    #[serde(default)]
    pub metrics_global_labels: std::collections::BTreeMap<String, String>,

    /// Evict metrics that have not been updated within this duration (across all
    /// metric kinds). `None` (the default) disables idle eviction, matching the
    /// built-in behavior. Accepts human-readable durations (e.g. `"5m"`).
    #[serde(default, with = "humantime_serde")]
    pub metrics_idle_timeout: Option<Duration>,

    /// Interval of the background upkeep loop that drives idle eviction / state
    /// maintenance for the Prometheus recorder. `None` (the default) uses the
    /// built-in 5-second interval. Accepts human-readable durations (e.g. `"10s"`).
    #[serde(default, with = "humantime_serde")]
    pub metrics_upkeep_timeout: Option<Duration>,

    /// Default API version to use when clients don't specify one.
    /// Used by the API versioning middleware. Defaults to 1.
    #[serde(default = "HttpConfig::default_api_version")]
    pub default_api_version: u32,

    /// Request deduplication configuration.
    /// When enabled, duplicate requests (same request-id) will be rejected
    /// while a request is still being processed.
    #[serde(default)]
    pub deduplication: Option<HttpDeduplicationConfig>,

    /// Maximum time to wait for graceful shutdown to complete.
    /// After this timeout, the server will force shutdown.
    /// By default `shutdown_timeout` is set to 30 seconds.
    #[serde(
        default = "HttpConfig::default_shutdown_timeout",
        with = "humantime_serde"
    )]
    pub shutdown_timeout: Duration,

    /// How long after shutdown begins streaming responses (`text/event-stream`,
    /// or marked with [`LongLivedStream`](crate::LongLivedStream)) are ended, so
    /// they don't hold graceful shutdown until `shutdown_timeout`. Their clients
    /// reconnect. Ordinary requests keep draining. Default `"0s"` (end them as
    /// soon as shutdown begins); `"off"` leaves streams running as before 0.9.
    #[serde(
        default = "HttpConfig::default_shutdown_stream_cutoff",
        deserialize_with = "deserialize_optional_duration_or_off"
    )]
    pub shutdown_stream_cutoff: Option<Duration>,

    /// How the client IP is resolved behind reverse proxies (`[http.client_ip]`).
    /// Defaults to the TCP peer address.
    #[serde(default)]
    pub client_ip: HttpClientIpConfig,

    /// Host names this service answers to; a request for any other `Host` is
    /// rejected with `400`. Exact names, IP literals, or `*.example.com` for any
    /// subdomain (not the apex). Empty (the default) disables the check.
    ///
    /// The liveness, readiness, and (when served on the main port) metrics
    /// routes are always exempt, because Kubernetes probes and scrapers address
    /// the pod by IP. `X-Forwarded-Host` is honoured only from a peer in
    /// `[http.client_ip] trusted_proxies`.
    #[serde(default)]
    pub allowed_hosts: Vec<String>,

    /// Additional path prefixes exempt from `allowed_hosts`.
    #[serde(default)]
    pub allowed_hosts_exempt_paths: Vec<String>,

    /// Middleware include/exclude configuration, from `[http.middleware]`:
    ///
    /// ```toml
    /// [http.middleware]
    /// exclude = ["rate-limiting"]   # or: include = [...]
    /// ```
    ///
    /// Before 0.9 this field was `#[serde(flatten)]`ed, so the documented
    /// `[http.middleware]` table was silently ignored and only `Include = [...]` /
    /// `Exclude = [...]` directly under `[http]` worked. That legacy form is still
    /// accepted when loading through [`Config`](crate::Config), with a deprecation
    /// warning.
    #[serde(default)]
    pub middleware: Option<HttpMiddlewareConfig>,
}

impl HttpConfig {
    ///
    /// Returns the full bind address as a string in the format "IP:PORT".
    ///
    pub fn full_bind_addr(&self) -> String {
        format!("{}:{}", self.bind_addr, self.bind_port)
    }

    /// Returns true if `bind_addr` is a loopback address (e.g. `127.0.0.1`, `::1`).
    pub fn bind_addr_is_loopback(&self) -> bool {
        self.bind_addr
            .parse::<std::net::IpAddr>()
            .map(|ip| ip.is_loopback())
            .unwrap_or(false)
    }

    fn default_bind_addr() -> String {
        // Default to all interfaces: a service targeting Kubernetes must be
        // reachable by the kubelet's health probes and by other pods, which
        // `127.0.0.1` (loopback) prevents.
        "0.0.0.0".into()
    }

    fn default_request_timeout() -> Option<Duration> {
        // Bound hung handlers by default so a stuck request cannot hold a
        // connection (and degrade readiness) indefinitely.
        Some(Duration::from_secs(60))
    }

    fn default_bind_port() -> u16 {
        3000
    }

    fn default_max_concurrent_requests() -> u32 {
        4096
    }

    fn default_max_requests_per_sec() -> u32 {
        100
    }

    fn default_max_payload_size_bytes() -> byte_unit::Byte {
        byte_unit::Byte::from_u64(32 * 1024)
    }

    fn default_trim_trailing_slash() -> bool {
        true
    }
    fn default_with_metrics() -> bool {
        true
    }
    fn default_liveness_route() -> String {
        "/live".into()
    }

    fn default_readiness_route() -> String {
        "/ready".into()
    }

    /// Default histogram buckets (seconds) used when `metrics_default_buckets` is unset.
    pub const DEFAULT_METRICS_BUCKETS: &'static [f64] = &[
        0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
    ];

    /// The effective default histogram buckets (`None` = summaries).
    #[cfg(feature = "metrics")]
    pub(crate) fn effective_metrics_default_buckets(&self) -> Option<Vec<f64>> {
        match &self.metrics_default_buckets {
            None => Some(Self::DEFAULT_METRICS_BUCKETS.to_vec()),
            Some(list) if list.is_empty() => None,
            Some(list) => Some(list.clone()),
        }
    }

    /// The separate metrics listener address, parsed (`None` = main port).
    ///
    /// # Errors
    ///
    /// When `metrics_bind_addr` is not a valid `ip:port` socket address.
    pub(crate) fn metrics_socket_addr(&self) -> crate::Result<Option<std::net::SocketAddr>> {
        self.metrics_bind_addr
            .as_deref()
            .map(|addr| {
                addr.parse().map_err(|_| {
                    crate::Error::invalid_input(format!(
                        "[http] metrics_bind_addr must be an ip:port socket address, e.g. \
                         \"0.0.0.0:9090\" (got \"{addr}\")"
                    ))
                })
            })
            .transpose()
    }

    fn default_metrics_route() -> String {
        "/metrics".into()
    }

    fn default_x_content_type_nosniff() -> bool {
        true
    }
    fn default_true() -> bool {
        true
    }
    fn default_x_frame_options() -> HttpXFrameConfig {
        HttpXFrameConfig(XFrameOptions::Deny)
    }

    fn default_api_version() -> u32 {
        1
    }

    fn default_shutdown_stream_cutoff() -> Option<Duration> {
        Some(Duration::ZERO)
    }

    fn default_shutdown_timeout() -> Duration {
        Duration::from_secs(30)
    }

    #[cfg(feature = "session")]
    fn default_session_ttl() -> Duration {
        Duration::from_secs(3600)
    }

    #[cfg(feature = "session")]
    fn default_session_anonymous_ttl() -> Duration {
        Duration::from_secs(600)
    }

    /// The effective anonymous-record cap of the in-memory store (`None` = unlimited).
    #[cfg(feature = "session")]
    pub(crate) fn effective_session_max_anonymous(&self) -> Option<usize> {
        #[cfg(feature = "keycloak")]
        let auth_code_flow = self
            .oidc
            .as_ref()
            .is_some_and(HttpOidcConfig::auth_code_flow_enabled);
        #[cfg(not(feature = "keycloak"))]
        let auth_code_flow = false;
        match self.session_max_anonymous {
            Some(0) => None,
            Some(max) => Some(max),
            None if auth_code_flow => Some(10_000),
            None => None,
        }
    }

    #[cfg(feature = "session")]
    fn default_session_secure_cookie() -> bool {
        true
    }

    /// Validates the HTTP configuration (bind address, limits, auth mutual
    /// exclusion, static directories, middleware dependencies), returning an
    /// error with actionable guidance on the first problem found.
    pub fn validate(&self) -> Result<()> {
        // Validate bind address
        if self.bind_addr.trim().is_empty() {
            return Err(crate::Error::invalid_input(
                "HTTP bind_addr is required. Set [http] bind_addr = \"0.0.0.0\" or \"127.0.0.1\" in config.",
            ));
        }

        // Validate bind address format (basic IP address validation)
        if self.bind_addr.parse::<std::net::IpAddr>().is_err() {
            return Err(crate::Error::invalid_input(
                "HTTP bind_addr must be a valid IP address. Examples: \"127.0.0.1\", \"0.0.0.0\", \"::1\"",
            ));
        }

        // Warn when bound to loopback: in a Kubernetes pod this is unreachable by
        // the kubelet's health probes and by other pods. Fine for local dev.
        if self.bind_addr_is_loopback() {
            tracing::warn!(
                bind_addr = %self.bind_addr,
                "HTTP server bound to a loopback address; it will be unreachable from \
                 outside the host (e.g. Kubernetes probes). Use \"0.0.0.0\" for deployments."
            );
        }

        // Validate max_concurrent_requests is not zero
        if self.max_concurrent_requests == 0 {
            return Err(crate::Error::invalid_input(
                "HTTP max_concurrent_requests must be > 0. Set [http] max_concurrent_requests = 4096 in config.",
            ));
        }

        #[cfg(feature = "keycloak")]
        if let Some(oidc_config) = &self.oidc {
            oidc_config.validate()?;
        }

        #[cfg(feature = "basic-auth")]
        if let Some(basic_auth_config) = &self.basic_auth {
            basic_auth_config.validate()?;
        }

        self.client_ip.validate()?;
        for host in &self.allowed_hosts {
            crate::fluent::HostPattern::parse(host).map_err(crate::Error::invalid_input)?;
        }

        if let Some(buckets) = &self.metrics_default_buckets
            && (buckets.iter().any(|b| !b.is_finite()) || buckets.windows(2).any(|w| w[0] >= w[1]))
        {
            return Err(crate::Error::invalid_input(
                "[http] metrics_default_buckets must be finite and strictly increasing \
                 (or [] to render histograms as summaries).",
            ));
        }

        if let Some(metrics_addr) = self.metrics_socket_addr()? {
            let same_port = metrics_addr.port() == self.bind_port;
            let main_ip = self.bind_addr.parse::<std::net::IpAddr>().ok();
            let overlapping_ip = main_ip.is_none_or(|ip| {
                ip == metrics_addr.ip() || ip.is_unspecified() || metrics_addr.ip().is_unspecified()
            });
            if same_port && overlapping_ip {
                return Err(crate::Error::invalid_input(
                    "[http] metrics_bind_addr must differ from the main bind address and port.",
                ));
            }
        }

        // `metrics_basic_auth` is deliberately independent of `basic_auth`/`oidc`: it is
        // never inspected by the mutual-exclusion checks below, so it coexists with
        // bearer-only OIDC (or plain Basic Auth) with no special-casing there.
        #[cfg(feature = "basic-auth")]
        if let Some(metrics_basic_auth) = &self.metrics_basic_auth {
            metrics_basic_auth.validate()?;
            if !cfg!(feature = "metrics") {
                return Err(crate::Error::invalid_input(
                    "[http.metrics_basic_auth] is configured but the `metrics` feature is not \
                     enabled; it has no effect. Add `metrics` to your Cargo.toml features.",
                ));
            }
            if !self.with_metrics {
                tracing::warn!(
                    "[http.metrics_basic_auth] is configured but with_metrics is false; it has no effect."
                );
            }
        }

        // Mutual exclusion: basic_auth and oidc cannot both be configured in bearer-only mode.
        // When OIDC auth code flow is enabled (redirect_uri set), Basic Auth can coexist
        // to serve API clients alongside browser-based OIDC login.
        #[cfg(all(feature = "basic-auth", feature = "keycloak"))]
        if let (Some(_basic_auth), Some(oidc)) = (&self.basic_auth, &self.oidc)
            && !oidc.auth_code_flow_enabled()
        {
            return Err(crate::Error::invalid_input(
                "Cannot configure both [http.basic_auth] and [http.oidc] in bearer-only mode. \
                 Either enable auth code flow by setting redirect_uri, or choose one authentication method.",
            ));
        }

        // Mutual exclusion: proxy_oidc cannot be used with basic_auth
        #[cfg(feature = "basic-auth")]
        if self.basic_auth.is_some() && self.proxy_oidc.is_some() {
            return Err(crate::Error::invalid_input(
                "Cannot configure both [http.basic_auth] and [http.proxy_oidc]. Choose one authentication method.",
            ));
        }

        // Mutual exclusion: proxy_oidc cannot be used with oidc
        #[cfg(feature = "keycloak")]
        if self.oidc.is_some() && self.proxy_oidc.is_some() {
            return Err(crate::Error::invalid_input(
                "Cannot configure both [http.oidc] and [http.proxy_oidc]. Choose one authentication method.",
            ));
        }

        // Validate individual static directories
        for dir in &self.directories {
            dir.validate()?;
        }

        // Validate that there's at most one fallback directory
        let fallback_count = self.directories.iter().filter(|d| d.is_fallback()).count();
        if fallback_count > 1 {
            return Err(crate::Error::invalid_input(
                "Only one static directory can be configured as fallback",
            ));
        }

        // Validate middleware dependencies
        if let Some(middleware_config) = &self.middleware {
            middleware_config.validate()?;

            // The OIDC authorization code flow keeps its state and tokens in the
            // session; bearer-only OIDC needs no session.
            #[cfg(feature = "keycloak")]
            if self
                .oidc
                .as_ref()
                .is_some_and(|o| o.auth_code_flow_enabled())
                && middleware_config.is_enabled(HttpMiddleware::Oidc)
                && !middleware_config.is_enabled(HttpMiddleware::Session)
            {
                return Err(crate::Error::invalid_input(
                    "The OIDC authorization code flow (redirect_uri set) requires the Session \
                     middleware. Remove 'session' from the [http.middleware] exclude list, or \
                     add both 'oidc' and 'session' to the include list.",
                ));
            }
        }

        // Warn when the per-process in-memory session store is used on a
        // non-loopback bind: sessions won't be shared across replicas.
        #[cfg(feature = "session")]
        if matches!(self.session_store, SessionStoreConfig::Memory) && !self.bind_addr_is_loopback()
        {
            tracing::warn!(
                "Using the in-memory session store while not bound to loopback. Sessions are \
                 per-process and will not be shared across replicas; configure \
                 [http.session_store] with type = \"postgres\" or \"redis\" for multi-replica \
                 deployments."
            );
        }

        // Opt-in: refuse a missing trust anchor in every environment. Runs before
        // the empty-secret check so the operator gets the message naming both settings.
        if let Some(proxy) = &self.proxy_oidc
            && proxy.require_trust_anchor
            && !proxy.has_trust_anchor()
        {
            return Err(crate::Error::config(
                "[http.proxy_oidc] require_trust_anchor = true, but no trust anchor is configured: \
                 set trusted_proxies (CIDR ranges of the proxy) or a non-empty shared_secret.",
            ));
        }

        // A configured-but-empty proxy shared secret (e.g. an unset `{{ VAR }}`)
        // is dangerous: it must never be honored as a trust anchor. Fail loudly so
        // the operator notices the unset secret instead of silently relying on it.
        if let Some(proxy) = &self.proxy_oidc
            && proxy
                .shared_secret
                .as_ref()
                .is_some_and(|s| s.0.trim().is_empty())
        {
            return Err(crate::Error::config(
                "[http.proxy_oidc] shared_secret is configured but empty (e.g. an unset \
                 environment variable). Remove it or provide a non-empty secret.",
            ));
        }

        #[cfg(feature = "session")]
        {
            if self.session_ttl.is_zero() || self.session_anonymous_ttl.is_zero() {
                return Err(crate::Error::invalid_input(
                    "session_ttl and session_anonymous_ttl must be greater than zero.",
                ));
            }
            if self.session_anonymous_ttl > self.session_ttl {
                return Err(crate::Error::invalid_input(
                    "session_anonymous_ttl must not exceed session_ttl.",
                ));
            }
        }

        // An external session store persists records outside the process, so they
        // must be HMAC-tagged with a stable, operator-supplied key (fail closed).
        #[cfg(feature = "session")]
        if self.session_store.is_external() {
            match &self.session_signing_key {
                None => {
                    return Err(crate::Error::config(
                        "session_store is external (postgres/redis) but no session_signing_key \
                         is configured. Set [http] session_signing_key (>= 32 bytes, stable \
                         across replicas) so session records can be HMAC-tagged against tampering.",
                    ));
                }
                Some(key) if key.0.len() < 32 => {
                    return Err(crate::Error::config(
                        "session_signing_key is too short; it must be at least 32 bytes.",
                    ));
                }
                Some(_) => {}
            }
        }

        // Warn if CORS is not explicitly configured (will use permissive defaults)
        // Only meaningful when the CORS layer can actually be installed: the
        // `cors` feature is compiled in and CORS isn't excluded in `[http.middleware]`.
        #[cfg(feature = "cors")]
        if self.cors.is_none()
            && self
                .middleware
                .as_ref()
                .is_none_or(|m| m.is_enabled(HttpMiddleware::Cors))
        {
            tracing::warn!(
                "No CORS configuration found. Permissive defaults will be used, \
                 which allows all origins. Consider configuring explicit CORS rules \
                 for production environments."
            );
        }

        // Warn (non-fatal) about metrics bucket lists that the recorder will
        // ignore or that would render incorrectly. An empty list is skipped at
        // setup time; non-ascending `le` bounds produce a malformed histogram.
        for entry in &self.metrics_buckets {
            if entry.buckets.is_empty() {
                tracing::warn!(
                    metric = %entry.metric,
                    "[[http.metrics_buckets]] entry has an empty bucket list; it will be \
                     ignored and the metric keeps its default rendering."
                );
            } else if entry.buckets.windows(2).any(|w| w[1] <= w[0]) {
                tracing::warn!(
                    metric = %entry.metric,
                    "[[http.metrics_buckets]] buckets are not strictly ascending; Prometheus \
                     histogram `le` upper bounds must increase monotonically."
                );
            }
        }

        Ok(())
    }
}

impl Default for HttpConfig {
    fn default() -> Self {
        HttpConfig {
            bind_addr: Self::default_bind_addr(),
            bind_port: Self::default_bind_port(),
            max_payload_size_bytes: Self::default_max_payload_size_bytes(),
            max_concurrent_requests: Self::default_max_concurrent_requests(),
            max_requests_per_sec: Self::default_max_requests_per_sec(),
            support_compression: false,
            with_metrics: Self::default_with_metrics(),
            trim_trailing_slash: Self::default_trim_trailing_slash(),
            request_timeout: Self::default_request_timeout(),
            liveness_route: Self::default_liveness_route(),
            readiness_route: Self::default_readiness_route(),
            readiness_check_database: Self::default_true(),
            metrics_route: Self::default_metrics_route(),
            x_content_type_nosniff: Self::default_x_content_type_nosniff(),
            x_frame_options: Self::default_x_frame_options(),
            hsts_max_age: None,
            hsts_include_subdomains: Self::default_true(),
            content_security_policy: None,
            default_api_version: Self::default_api_version(),
            directories: Vec::new(),
            #[cfg(feature = "session")]
            session_secure_cookie: Self::default_session_secure_cookie(),
            #[cfg(feature = "session")]
            session_same_site: SameSiteConfig::default(),
            #[cfg(feature = "session")]
            session_store: SessionStoreConfig::default(),
            #[cfg(feature = "session")]
            session_signing_key: None,
            #[cfg(feature = "session")]
            session_ttl: Self::default_session_ttl(),
            #[cfg(feature = "session")]
            session_anonymous_ttl: Self::default_session_anonymous_ttl(),
            #[cfg(feature = "session")]
            session_max_anonymous: None,
            #[cfg(feature = "keycloak")]
            oidc: None,
            #[cfg(feature = "basic-auth")]
            basic_auth: None,
            #[cfg(feature = "basic-auth")]
            metrics_basic_auth: None,
            proxy_oidc: None,
            cors: None,
            metrics_buckets: Vec::new(),
            metrics_default_buckets: None,
            metrics_bind_addr: None,
            metrics_global_labels: std::collections::BTreeMap::new(),
            metrics_idle_timeout: None,
            metrics_upkeep_timeout: None,
            deduplication: None,
            shutdown_timeout: Self::default_shutdown_timeout(),
            shutdown_stream_cutoff: Self::default_shutdown_stream_cutoff(),
            client_ip: HttpClientIpConfig::default(),
            allowed_hosts: Vec::new(),
            allowed_hosts_exempt_paths: Vec::new(),
            middleware: None,
        }
    }
}

/// Configuration wrapper for the X-Frame-Options security header.
///
/// This wrapper enables custom TOML deserialization for the `XFrameOptions` enum
/// from the `axum-helmet` crate. It supports three variants:
///
/// - `"DENY"` or `"deny"` - Prevents the page from being displayed in a frame
/// - `"SAMEORIGIN"` or `"sameorigin"` - Allows framing only from the same origin
/// - Any other string - Treated as `AllowFrom(url)` to allow specific origins
///
/// # Examples
///
/// In TOML configuration:
/// ```toml
/// x_frame_options = "DENY"           # Denies all framing
/// x_frame_options = "SAMEORIGIN"     # Same-origin only
/// x_frame_options = "https://example.com"  # Allow specific origin
/// ```
#[derive(Clone)]
pub struct HttpXFrameConfig(pub XFrameOptions);

impl HttpXFrameConfig {
    /// `X-Frame-Options: DENY` — disallow framing entirely.
    pub fn deny() -> Self {
        HttpXFrameConfig(XFrameOptions::Deny)
    }
    /// `X-Frame-Options: SAMEORIGIN` — allow framing only from the same origin.
    pub fn same_origin() -> Self {
        HttpXFrameConfig(XFrameOptions::SameOrigin)
    }
    /// `X-Frame-Options: ALLOW-FROM <url>` — allow framing from the given origin.
    pub fn allow_from(url: impl Into<String>) -> Self {
        HttpXFrameConfig(XFrameOptions::AllowFrom(url.into()))
    }
}

impl Default for HttpXFrameConfig {
    fn default() -> Self {
        HttpXFrameConfig(XFrameOptions::SameOrigin)
    }
}

impl std::fmt::Debug for HttpXFrameConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl<'de> Deserialize<'de> for HttpXFrameConfig {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        let x_frame_options = match s.to_uppercase().as_str() {
            "DENY" => XFrameOptions::Deny,
            "SAMEORIGIN" => XFrameOptions::SameOrigin,
            _ => XFrameOptions::AllowFrom(s),
        };
        Ok(HttpXFrameConfig(x_frame_options))
    }
}

/// Deserializes a human-readable duration (`"5s"`) or `"off"` (`None`).
fn deserialize_optional_duration_or_off<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<Duration>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = String::deserialize(deserializer)?;
    if value.trim().eq_ignore_ascii_case("off") {
        return Ok(None);
    }
    humantime_serde::re::humantime::parse_duration(value.trim())
        .map(Some)
        .map_err(serde::de::Error::custom)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Config;

    #[cfg(feature = "session-postgres")]
    #[test]
    fn external_session_store_requires_signing_key() {
        let mut config = Config::<()>::from_toml("").unwrap();
        config.http.session_store = SessionStoreConfig::Postgres;

        // No key → validation fails.
        assert!(
            config.http.validate().is_err(),
            "external store without a signing key must fail validation"
        );

        // Too-short key → fails.
        config.http.session_signing_key = Some(Sensitive::from("short"));
        assert!(config.http.validate().is_err(), "short key must fail");

        // A sufficiently long key → passes.
        config.http.session_signing_key = Some(Sensitive::from("0123456789abcdef0123456789abcdef"));
        assert!(config.http.validate().is_ok(), "valid key should pass");
    }

    #[cfg(feature = "keycloak")]
    fn bearer_only_oidc_config() -> HttpOidcConfig {
        HttpOidcConfig {
            issuer_url: "https://idp.example.com".to_string(),
            client_id: "my-service".to_string(),
            client_secret: Sensitive::from("secret"),
            ..Default::default()
        }
    }

    #[cfg(all(feature = "basic-auth", feature = "keycloak"))]
    fn valid_basic_auth_config() -> HttpBasicAuthConfig {
        HttpBasicAuthConfig {
            mode: BasicAuthMode::Basic,
            users: vec![BasicAuthUser {
                username: "prometheus".to_string(),
                password: Sensitive::from("scrape-secret"),
                email: None,
                groups: Vec::new(),
                roles: Vec::new(),
                preferred_username: None,
            }],
            ..Default::default()
        }
    }

    #[cfg(feature = "keycloak")]
    #[test]
    fn auth_code_flow_requires_session_middleware() {
        let mut config = Config::<()>::from_toml("").unwrap();
        config.http.oidc = Some(HttpOidcConfig {
            redirect_uri: Some("https://app.example.com/auth/callback".to_string()),
            ..bearer_only_oidc_config()
        });

        config.http.middleware = Some(HttpMiddlewareConfig::Exclude(vec![HttpMiddleware::Session]));
        let error = config.http.validate().unwrap_err();
        assert!(
            error.to_string().contains("requires the Session"),
            "{error}"
        );

        config.http.middleware = Some(HttpMiddlewareConfig::Include(vec![HttpMiddleware::Oidc]));
        assert!(
            config.http.validate().is_err(),
            "include oidc without session"
        );

        config.http.middleware = Some(HttpMiddlewareConfig::Include(vec![
            HttpMiddleware::Oidc,
            HttpMiddleware::Session,
        ]));
        assert!(config.http.validate().is_ok(), "both included");

        config.http.middleware = Some(HttpMiddlewareConfig::Exclude(vec![
            HttpMiddleware::Oidc,
            HttpMiddleware::Session,
        ]));
        assert!(config.http.validate().is_ok(), "both excluded");
    }

    /// Bearer-only OIDC and configs without OIDC need no session.
    #[cfg(feature = "keycloak")]
    #[test]
    fn session_can_be_excluded_without_the_auth_code_flow() {
        let mut config = Config::<()>::from_toml("").unwrap();
        config.http.middleware = Some(HttpMiddlewareConfig::Exclude(vec![HttpMiddleware::Session]));
        assert!(config.http.validate().is_ok(), "no OIDC configured");

        config.http.oidc = Some(bearer_only_oidc_config());
        assert!(config.http.validate().is_ok(), "bearer-only OIDC");
    }

    /// The whole point of `metrics_basic_auth`: it must coexist with bearer-only
    /// OIDC (no `redirect_uri`) without tripping the mutual-exclusion check below,
    /// since the two are never both configured under `[http.basic_auth]`/`[http.oidc]`.
    #[cfg(all(feature = "basic-auth", feature = "keycloak"))]
    #[test]
    fn metrics_basic_auth_coexists_with_bearer_only_oidc() {
        let mut config = Config::<()>::from_toml("").unwrap();
        config.http.oidc = Some(bearer_only_oidc_config());
        config.http.basic_auth = None;
        config.http.metrics_basic_auth = Some(valid_basic_auth_config());

        assert!(
            config.http.validate().is_ok(),
            "metrics_basic_auth must coexist with bearer-only oidc: {:?}",
            config.http.validate()
        );
    }

    /// Regression guard: plain `[http.basic_auth]` + bearer-only `[http.oidc]`
    /// (no `metrics_basic_auth` involved) must still be rejected — this branch
    /// had no test coverage before `metrics_basic_auth` was introduced.
    #[cfg(all(feature = "basic-auth", feature = "keycloak"))]
    #[test]
    fn basic_auth_and_bearer_only_oidc_still_rejected_without_metrics_scoping() {
        let mut config = Config::<()>::from_toml("").unwrap();
        config.http.oidc = Some(bearer_only_oidc_config());
        config.http.basic_auth = Some(valid_basic_auth_config());
        config.http.metrics_basic_auth = None;

        let err = config
            .http
            .validate()
            .expect_err("basic_auth + bearer-only oidc must still be rejected");
        assert!(err.to_string().contains("Cannot configure both"));
    }

    #[test]
    fn metrics_default_buckets_are_validated() {
        let mut config = Config::<()>::from_toml("").unwrap();
        config.http.metrics_default_buckets = Some(vec![0.1, 0.1]);
        assert!(config.http.validate().is_err());
        config.http.metrics_default_buckets = Some(vec![0.1, f64::NAN]);
        assert!(config.http.validate().is_err());
        config.http.metrics_default_buckets = Some(vec![]);
        assert!(config.http.validate().is_ok());
        config.http.metrics_default_buckets = Some(vec![0.1, 1.0]);
        assert!(config.http.validate().is_ok());
    }

    #[test]
    fn metrics_bind_addr_is_validated() {
        let mut config = Config::<()>::from_toml("").unwrap();
        config.http.bind_addr = "0.0.0.0".into();
        config.http.bind_port = 3000;
        config.http.metrics_bind_addr = Some("not an addr".into());
        assert!(config.http.validate().is_err());
        config.http.metrics_bind_addr = Some("127.0.0.1:3000".into());
        assert!(
            config.http.validate().is_err(),
            "same port as an unspecified main bind"
        );
        config.http.metrics_bind_addr = Some("0.0.0.0:9090".into());
        assert!(config.http.validate().is_ok());
        config.http.bind_addr = "127.0.0.1".into();
        config.http.metrics_bind_addr = Some("10.0.0.1:3000".into());
        assert!(
            config.http.validate().is_ok(),
            "same port, different address"
        );
    }

    #[cfg(feature = "session")]
    #[test]
    fn memory_session_store_needs_no_signing_key() {
        let config = Config::<()>::from_toml("").unwrap();
        assert!(matches!(
            config.http.session_store,
            SessionStoreConfig::Memory
        ));
        assert!(
            config.http.validate().is_ok(),
            "in-memory store must not require a signing key"
        );
    }

    #[test]
    fn test_x_content_type_nosniff_default() {
        let config_str = r#"
[http]
bind_addr = "127.0.0.1"
bind_port = 3000
max_payload_size_bytes = "1KiB"
        "#;

        let config: Config = config_str.parse().unwrap();
        assert!(config.http.x_content_type_nosniff);
    }

    #[test]
    fn test_x_content_type_nosniff_enabled() {
        let config_str = r#"
[http]
bind_addr = "127.0.0.1"
bind_port = 3000
max_payload_size_bytes = "1KiB"
x_content_type_nosniff = true
        "#;

        let config: Config = config_str.parse().unwrap();
        assert!(config.http.x_content_type_nosniff);
    }

    #[test]
    fn test_x_content_type_nosniff_disabled() {
        let config_str = r#"
[http]
bind_addr = "127.0.0.1"
bind_port = 3000
max_payload_size_bytes = "1KiB"
x_content_type_nosniff = false
        "#;

        let config: Config = config_str.parse().unwrap();
        assert!(!config.http.x_content_type_nosniff);
    }

    #[test]
    fn test_x_frame_options_default() {
        let config_str = r#"
[http]
bind_addr = "127.0.0.1"
bind_port = 3000
max_payload_size_bytes = "1KiB"
        "#;

        let config: Config = config_str.parse().unwrap();
        assert!(matches!(config.http.x_frame_options.0, XFrameOptions::Deny));
    }

    #[test]
    fn test_x_frame_options_deny() {
        let config_str = r#"
[http]
bind_addr = "127.0.0.1"
bind_port = 3000
max_payload_size_bytes = "1KiB"
x_frame_options = "DENY"
        "#;

        let config: Config = config_str.parse().unwrap();
        assert!(matches!(config.http.x_frame_options.0, XFrameOptions::Deny));
    }

    #[test]
    fn test_x_frame_options_deny_lowercase() {
        let config_str = r#"
[http]
bind_addr = "127.0.0.1"
bind_port = 3000
max_payload_size_bytes = "1KiB"
x_frame_options = "deny"
        "#;

        let config: Config = config_str.parse().unwrap();
        assert!(matches!(config.http.x_frame_options.0, XFrameOptions::Deny));
    }

    #[test]
    fn test_x_frame_options_sameorigin() {
        let config_str = r#"
[http]
bind_addr = "127.0.0.1"
bind_port = 3000
max_payload_size_bytes = "1KiB"
x_frame_options = "SAMEORIGIN"
        "#;

        let config: Config = config_str.parse().unwrap();
        assert!(matches!(
            config.http.x_frame_options.0,
            XFrameOptions::SameOrigin
        ));
    }

    #[test]
    fn test_x_frame_options_sameorigin_lowercase() {
        let config_str = r#"
[http]
bind_addr = "127.0.0.1"
bind_port = 3000
max_payload_size_bytes = "1KiB"
x_frame_options = "sameorigin"
        "#;

        let config: Config = config_str.parse().unwrap();
        assert!(matches!(
            config.http.x_frame_options.0,
            XFrameOptions::SameOrigin
        ));
    }

    #[test]
    fn test_x_frame_options_allow_from() {
        let config_str = r#"
[http]
bind_addr = "127.0.0.1"
bind_port = 3000
max_payload_size_bytes = "1KiB"
x_frame_options = "https://example.com"
        "#;

        let config: Config = config_str.parse().unwrap();
        match &config.http.x_frame_options.0 {
            XFrameOptions::AllowFrom(url) => {
                assert_eq!(url, "https://example.com");
            }
            _ => panic!("Expected AllowFrom variant"),
        }
    }

    #[test]
    fn test_x_frame_options_allow_from_with_port() {
        let config_str = r#"
[http]
bind_addr = "127.0.0.1"
bind_port = 3000
max_payload_size_bytes = "1KiB"
x_frame_options = "https://example.com:8080"
        "#;

        let config: Config = config_str.parse().unwrap();
        match &config.http.x_frame_options.0 {
            XFrameOptions::AllowFrom(url) => {
                assert_eq!(url, "https://example.com:8080");
            }
            _ => panic!("Expected AllowFrom variant"),
        }
    }

    #[test]
    fn test_security_headers_combined() {
        let config_str = r#"
[http]
bind_addr = "127.0.0.1"
bind_port = 3000
max_payload_size_bytes = "1KiB"
x_content_type_nosniff = true
x_frame_options = "SAMEORIGIN"
        "#;

        let config: Config = config_str.parse().unwrap();
        assert!(config.http.x_content_type_nosniff);
        assert!(matches!(
            config.http.x_frame_options.0,
            XFrameOptions::SameOrigin
        ));
    }

    #[test]
    fn test_security_headers_in_default_config() {
        let config = Config::new();
        assert!(config.http.x_content_type_nosniff);
        assert!(matches!(config.http.x_frame_options.0, XFrameOptions::Deny));
    }

    #[cfg(not(feature = "cors"))]
    #[tracing_test::traced_test]
    #[test]
    fn no_cors_warning_without_cors_feature() {
        let config = Config::<()>::from_toml("").unwrap();
        config.http.validate().unwrap();
        assert!(!logs_contain("No CORS configuration"));
    }

    #[cfg(feature = "cors")]
    #[tracing_test::traced_test]
    #[test]
    fn cors_warning_logged_when_unconfigured() {
        let config = Config::<()>::from_toml("").unwrap();
        config.http.validate().unwrap();
        assert!(logs_contain("No CORS configuration"));
    }

    #[cfg(feature = "cors")]
    #[tracing_test::traced_test]
    #[test]
    fn no_cors_warning_when_cors_excluded() {
        let mut config = Config::<()>::from_toml("").unwrap();
        config.http.middleware = Some(HttpMiddlewareConfig::Exclude(vec![HttpMiddleware::Cors]));
        config.http.validate().unwrap();
        assert!(!logs_contain("No CORS configuration"));
    }
}
