//!
//! Configuration structures and utilities for wiring up the application or service.
//!
//! A configuration can be created in many ways:
//! - From an environment-specific TOML file via `Config::from_rust_env` or `Config::from_toml_file`
//! - From a TOML string via `Config::from_toml`
//! - Constructed programmatically via the builder methods on `Config`
//!
//! In both TOML-based methods, environment variables can be referenced in the TOML
//! using the `{{ VAR_NAME }}` syntax, and they will be substituted with the corresponding
//! environment variable value. This keeps sensitive information out of the TOML files.
//! Substitution understands TOML: placeholders in comments are skipped, values are
//! escaped for the string they land in, unset variables are an error unless the
//! placeholder has a default (`{{ VAR | "x" }}`) or is optional (`{{ VAR? }}`), and
//! placeholders can be typed (`{{ PORT:int }}`). See the [`placeholders`] module.
//!
//! Configuration is split into logical sections, each represented by their own struct:
//!
//! - `HttpConfig` for HTTP server settings
//! - `DatabaseConfig` for database connection pool settings
//! - `LoggingConfig` for logging and tracing settings
//! - `StaticDirConfig` for static file serving settings
//!
//! # Extending Configuration
//!
//! The `Config` struct supports application-specific configuration through a generic
//! type parameter. Custom fields are flattened into the root TOML structure:
//!
//! ```rust
//! use axum_conf::Config;
//! use serde::Deserialize;
//!
//! #[derive(Debug, Clone, Default, Deserialize)]
//! struct MyAppConfig {
//!     #[serde(default)]
//!     api_key: String,
//!     #[serde(default)]
//!     feature_enabled: bool,
//! }
//!
//! // Root-level fields must come BEFORE section headers in TOML
//! let config: Config<MyAppConfig> = r#"
//! api_key = "secret"
//! feature_enabled = true
//!
//! [http]
//! bind_port = 3000
//! max_payload_size_bytes = "1KiB"
//! "#.parse().unwrap();
//!
//! assert_eq!(config.app.api_key, "secret");
//! assert!(config.app.feature_enabled);
//! ```
//!
//! For applications that don't need custom configuration, use `Config::new()`:
//!
//! ```rust
//! use axum_conf::Config;
//!
//! let config = Config::new();
//! ```
//!
//!
mod http;
mod load;
mod logging;
pub mod placeholders;

pub(crate) use http::canonical_ip;
pub use load::{AppSection, LoadOptions, UnknownKey, UnknownKeys};

#[cfg(feature = "postgres")]
mod database;
#[cfg(feature = "postgres")]
pub use database::DatabaseConfig;

pub use http::{
    AllRoles, AnyRole, ApplicationRole, ApplicationRoles, AuthMethod, AuthenticatedIdentity,
    ClientIpSource, CorsHeader, CorsMethod, HttpClientIpConfig, HttpConfig, HttpCorsConfig,
    HttpDeduplicationConfig, HttpMiddleware, HttpMiddlewareConfig, HttpProxyOidcConfig,
    HttpXFrameConfig, MetricBucketsConfig, MetricMatch, SharedIdentity, StaticDirConfig,
    StaticDirRoute, WithRole, XFrameOptions,
};
#[cfg(feature = "keycloak")]
pub use http::{AuthRoutes, HttpOidcConfig};
#[cfg(feature = "basic-auth")]
pub use http::{BasicAuthApiKey, BasicAuthMode, BasicAuthUser, HttpBasicAuthConfig};
#[cfg(feature = "circuit-breaker")]
pub use http::{CircuitBreakerConfig, CircuitBreakerTargetConfig};
#[cfg(feature = "session")]
pub use http::{SameSiteConfig, SessionStoreConfig};
pub use logging::{LogFormat, LogQuery, LoggingConfig};

#[cfg(feature = "opentelemetry")]
mod opentelemetry;
#[cfg(feature = "opentelemetry")]
pub use opentelemetry::OpenTelemetryConfig;

#[cfg(feature = "postgres")]
use sqlx_postgres::{
    PgConnectOptions as PoolConnectOptions, PgPool as Pool, PgPoolOptions as PoolOptions,
};

pub use byte_unit::Byte;

use {
    crate::{Error, Result},
    serde::{Deserialize, de::DeserializeOwned},
    std::{env, fs, str::FromStr, time::Duration},
    tracing_subscriber::{EnvFilter, Layer, Registry, layer::Layered},
};

/// The base subscriber type with fmt layer and env filter pre-configured.
///
/// This type is used as the input to [`Config::setup_tracing_with`], allowing
/// you to add additional layers before initialization.
pub type TracingBase =
    Layered<EnvFilter, Layered<Box<dyn Layer<Registry> + Send + Sync>, Registry>>;

/// Root configuration structure for axum-conf applications.
///
/// # Generic Parameter
///
/// The type parameter `T` allows applications to extend configuration with custom fields.
/// These fields are flattened into the root TOML structure using `#[serde(flatten)]`.
///
/// - Use `Config<()>` (the default) for applications without custom config
/// - Use `Config<YourType>` where `YourType: DeserializeOwned + Clone + Default`
///
/// # Example with Custom Config
///
/// ```rust
/// use axum_conf::Config;
/// use serde::Deserialize;
///
/// #[derive(Debug, Clone, Default, Deserialize)]
/// struct AppSettings {
///     #[serde(default)]
///     cache_ttl_secs: u64,
///     #[serde(default)]
///     debug_mode: bool,
/// }
///
/// // Root-level fields must come BEFORE section headers in TOML
/// let toml = r#"
/// cache_ttl_secs = 300
/// debug_mode = false
///
/// [http]
/// bind_port = 8080
/// max_payload_size_bytes = "1KiB"
/// "#;
///
/// let config: Config<AppSettings> = toml.parse().unwrap();
/// println!("Cache TTL: {}", config.app.cache_ttl_secs);
/// ```
#[derive(Debug, Clone, Deserialize)]
#[serde(bound = "T: DeserializeOwned")]
pub struct Config<T = ()>
where
    T: Clone + Default,
{
    /// HTTP server configuration (binding, middleware, routes, auth).
    #[serde(default)]
    pub http: HttpConfig,
    /// PostgreSQL connection pool configuration (`postgres` feature).
    #[cfg(feature = "postgres")]
    #[serde(default)]
    pub database: DatabaseConfig,
    /// Logging and tracing configuration.
    #[serde(default)]
    pub logging: LoggingConfig,
    /// Per-target circuit breaker configuration (`circuit-breaker` feature).
    #[cfg(feature = "circuit-breaker")]
    #[serde(default)]
    pub circuit_breaker: CircuitBreakerConfig,
    /// Application-specific configuration.
    ///
    /// Fields from this type are flattened into the root TOML structure,
    /// meaning they appear alongside `[http]`, `[database]`, etc. rather
    /// than under an `[app]` section.
    ///
    /// Defaults to `()` (unit type) when no custom configuration is needed.
    #[serde(flatten, default)]
    pub app: T,

    /// Whether the service is running in a production environment, resolved from
    /// `RUST_ENV` at load time (empty / `prod` / `production` / `release` ⇒ `true`).
    ///
    /// This is **not** part of the TOML surface (`#[serde(skip)]`); it is the single
    /// source of truth for fail-safe production behavior (restrictive CORS defaults,
    /// OIDC audience fail-closed, proxy-header fail-closed) so those code paths never
    /// read `std::env` directly. Defaults to `true` (fail-safe) when unknown.
    #[serde(skip, default = "default_is_production")]
    pub(crate) is_production: bool,
}

/// Default for [`Config::is_production`]: assume production (fail-safe) when the
/// environment is unknown.
fn default_is_production() -> bool {
    true
}

/// Returns whether `rust_env` denotes a production environment. An empty value is
/// treated as production so that an unset `RUST_ENV` fails safe. Mirrors the historic
/// inline check in `setup_cors`.
pub(crate) fn is_production_env(rust_env: &str) -> bool {
    let env = rust_env.trim().to_lowercase();
    env.is_empty() || env == "prod" || env == "production" || env == "release"
}

impl<T> Default for Config<T>
where
    T: DeserializeOwned + Clone + Default,
{
    ///
    /// Creates a default configuration.
    /// This will attempt to load configuration from the file based on the RUST_ENV
    /// environment variable falling back to a default configuration if the environment
    /// variable is not set. Configuration files should be located in the "config/"
    /// directory of your project.
    ///
    fn default() -> Self {
        match Self::from_rust_env() {
            Ok(config) => config,
            Err(_) => Config {
                http: HttpConfig::default(),
                #[cfg(feature = "postgres")]
                database: DatabaseConfig::default(),
                logging: LoggingConfig::default(),
                #[cfg(feature = "circuit-breaker")]
                circuit_breaker: CircuitBreakerConfig::default(),
                app: T::default(),
                is_production: default_is_production(),
            },
        }
    }
}

impl Config<()> {
    /// Creates a new default configuration without application-specific fields.
    ///
    /// This is a convenience method equivalent to `Config::<()>::default()` but
    /// avoids requiring explicit type annotations.
    ///
    /// # Example
    ///
    /// ```rust
    /// use axum_conf::Config;
    ///
    /// let config = Config::new();
    /// ```
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl<T> Config<T>
where
    T: DeserializeOwned + Clone + Default,
{
    ///
    /// Loads the configuration from a file based on the RUST_ENV environment variable.
    /// If RUST_ENV is not set, defaults to "prod".
    ///
    pub fn from_rust_env() -> Result<Config<T>> {
        Self::from_toml_file(env::var("RUST_ENV")?)
    }

    ///
    /// Given an environment name, loads the corresponding configuration file,
    /// substitutes any environment variables, and returns a Config struct.
    /// The configuration file is expected to be located at "config/{env}.toml"
    /// where {env} is the provided environment name (e.g., "dev", "prod").
    ///
    pub fn from_toml_file(env: impl AsRef<str>) -> Result<Config<T>> {
        let env = env.as_ref();
        let path = format!("config/{env}.toml");
        let text = fs::read_to_string(path)?;
        let mut config = Self::from_toml(&text)?;
        // Resolve the deployment environment once, here, so no downstream code
        // path needs to read `RUST_ENV` from the process environment.
        config.is_production = is_production_env(env);
        Ok(config)
    }

    ///
    /// Parses a configuration string in TOML format into a Config struct.
    ///
    /// Note: this does **not** consult `RUST_ENV`, so the resolved production flag
    /// defaults to `true` (the fail-safe posture — restrictive CORS, OIDC audience
    /// and proxy-header fail-closed). Use [`from_toml_file`] / [`from_rust_env`] to
    /// resolve it from the environment, or [`with_production`] to set it
    /// explicitly when building config programmatically (e.g. in tests/dev).
    ///
    /// [`from_toml_file`]: Config::from_toml_file
    /// [`from_rust_env`]: Config::from_rust_env
    /// [`with_production`]: Config::with_production
    ///
    /// # Errors
    ///
    /// Returns a configuration error listing **every** placeholder problem (unset
    /// variables without a default, type mismatches, unsafe values, malformed
    /// placeholders) or the TOML parse error. The error's source is a
    /// [`placeholders::PlaceholderErrors`] for placeholder problems.
    pub fn from_toml(toml_str: &str) -> Result<Config<T>> {
        toml_str.parse()
    }

    /// Parses a TOML configuration string with [`LoadOptions`]: strict mode
    /// (reject unknown keys, with "did you mean" suggestions) and/or the
    /// application config in its own table.
    ///
    /// # Errors
    ///
    /// As [`Config::from_toml`]; in strict mode also a configuration error whose
    /// source is an [`UnknownKeys`] listing every unknown key.
    pub fn from_toml_with(toml_str: &str, options: &LoadOptions) -> Result<Config<T>> {
        // A single substitution pass: values are never expanded a second time.
        let text = placeholders::substitute(toml_str, placeholders::env_resolver)?;
        Ok(Self::parse_substituted(&text, options)?)
    }

    /// Like [`Config::from_toml_file`], loading with [`LoadOptions`].
    ///
    /// # Errors
    ///
    /// As [`Config::from_toml_file`] and [`Config::from_toml_with`].
    pub fn from_toml_file_with(env: impl AsRef<str>, options: &LoadOptions) -> Result<Config<T>> {
        let env = env.as_ref();
        let text = fs::read_to_string(format!("config/{env}.toml"))?;
        let mut config = Self::from_toml_with(&text, options)?;
        config.is_production = is_production_env(env);
        Ok(config)
    }

    /// Overrides whether the service is treated as running in production.
    ///
    /// Drives fail-safe behavior (restrictive CORS defaults, OIDC audience and
    /// proxy-header fail-closed). Normally resolved from `RUST_ENV` at load; set it
    /// explicitly when constructing config without a config file.
    #[must_use]
    pub fn with_production(mut self, is_production: bool) -> Self {
        self.is_production = is_production;
        self
    }

    /// Sets the HTTP server bind address of the HttpConfig.
    #[must_use]
    pub fn with_bind_addr<S: AsRef<str>>(mut self, addr: S) -> Self {
        self.http.bind_addr = addr.as_ref().into();
        self
    }

    /// Sets the HTTP server bind port of the HttpConfig.
    #[must_use]
    pub fn with_bind_port(mut self, port: u16) -> Self {
        self.http.bind_port = port;
        self
    }

    /// Sets the maximum number of concurrent requests of the HttpConfig.
    #[must_use]
    pub fn with_max_concurrent_requests(mut self, max: u32) -> Self {
        self.http.max_concurrent_requests = max;
        self
    }

    /// Sets the request timeout duration of the HttpConfig.
    #[must_use]
    pub fn with_request_timeout(mut self, timeout: Duration) -> Self {
        self.http.request_timeout = Some(timeout);
        self
    }

    /// Sets the X-Frame-Options header configuration of the HttpConfig.
    #[must_use]
    pub fn with_x_frame_options(mut self, x_frame: HttpXFrameConfig) -> Self {
        self.http.x_frame_options = x_frame;
        self
    }

    /// Enables or disables the X-Content-Type-Options header in the HttpConfig.
    #[must_use]
    pub fn with_x_content_type_nosniff(mut self, enable: bool) -> Self {
        self.http.x_content_type_nosniff = enable;
        self
    }

    /// Sets the maximum payload size in bytes of the HttpConfig.
    #[must_use]
    pub fn with_max_payload_size_bytes(mut self, size: u64) -> Self {
        self.http.max_payload_size_bytes = Byte::from_u64(size);
        self
    }

    /// Enables or disables compression support in the HttpConfig.
    #[must_use]
    pub fn with_compression(mut self, enable: bool) -> Self {
        self.http.support_compression = enable;
        self
    }

    /// Enables or disables trailing slash trimming in the HttpConfig.
    #[must_use]
    pub fn with_trim_trailing_slash(mut self, enable: bool) -> Self {
        self.http.trim_trailing_slash = enable;
        self
    }

    /// Sets the liveness route path of the HttpConfig.
    #[must_use]
    pub fn with_liveness_route(mut self, route: &str) -> Self {
        self.http.liveness_route = route.into();
        self
    }

    /// Sets the readiness route path of the HttpConfig.
    #[must_use]
    pub fn with_readiness_route(mut self, route: &str) -> Self {
        self.http.readiness_route = route.into();
        self
    }

    /// Sets the metrics route path of the HttpConfig.
    #[must_use]
    pub fn with_metrics_route(mut self, route: &str) -> Self {
        self.http.metrics_route = route.into();
        self
    }

    /// Adds a per-metric Prometheus histogram bucket override (exact-name match).
    ///
    /// Turns a metric recorded via the global `metrics` facade into a true
    /// bucketed histogram (`_bucket{le=…}`) instead of the default summary.
    /// `metric` is the **raw** recorded name (facade metrics are not
    /// `axum_conf_`-prefixed). `buckets` are ascending `le` upper bounds.
    #[must_use]
    pub fn with_metric_buckets(
        mut self,
        metric: impl Into<String>,
        buckets: impl Into<Vec<f64>>,
    ) -> Self {
        self.http.metrics_buckets.push(MetricBucketsConfig {
            metric: metric.into(),
            r#match: MetricMatch::Full,
            buckets: buckets.into(),
        });
        self
    }

    /// Adds a per-metric histogram bucket override with an explicit match mode
    /// ([`MetricMatch::Full`], [`Prefix`], or [`Suffix`]).
    ///
    /// [`Prefix`]: MetricMatch::Prefix
    /// [`Suffix`]: MetricMatch::Suffix
    #[must_use]
    pub fn with_metric_buckets_matched(
        mut self,
        metric: impl Into<String>,
        r#match: MetricMatch,
        buckets: impl Into<Vec<f64>>,
    ) -> Self {
        self.http.metrics_buckets.push(MetricBucketsConfig {
            metric: metric.into(),
            r#match,
            buckets: buckets.into(),
        });
        self
    }

    /// Adds a global constant label applied to every exported Prometheus series.
    #[must_use]
    pub fn with_metrics_global_label(
        mut self,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Self {
        self.http
            .metrics_global_labels
            .insert(key.into(), value.into());
        self
    }

    /// Evicts metrics not updated within `timeout`. Disabled by default.
    #[must_use]
    pub fn with_metrics_idle_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.http.metrics_idle_timeout = Some(timeout);
        self
    }

    /// Sets the interval of the recorder's background upkeep loop.
    /// Defaults to 5 seconds when unset.
    #[must_use]
    pub fn with_metrics_upkeep_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.http.metrics_upkeep_timeout = Some(timeout);
        self
    }

    /// Sets the Postgres database connection URL of the DatabaseConfig.
    #[cfg(feature = "postgres")]
    #[must_use]
    pub fn with_pg_url(mut self, url: &str) -> Self {
        self.database.url = url.into();
        self
    }

    /// Sets the maximum pool size of the DatabaseConfig.
    #[cfg(feature = "postgres")]
    #[must_use]
    pub fn with_pg_max_pool_size(mut self, size: u8) -> Self {
        self.database.max_pool_size = size;
        self
    }

    /// Sets the maximum idle time duration of the DatabaseConfig.
    #[cfg(feature = "postgres")]
    #[must_use]
    pub fn with_pg_max_idle_time(mut self, duration: Duration) -> Self {
        self.database.max_idle_time = Some(duration);
        self
    }

    /// Sets the log format of the LoggingConfig.
    #[must_use]
    pub fn with_log_format(mut self, format: LogFormat) -> Self {
        self.logging.format = format;
        self
    }

    /// Sets the OIDC configuration of the HttpConfig.
    /// The default OIDC configuration is empty and must be set explicitly
    /// either programmatically or via TOML.
    #[cfg(feature = "keycloak")]
    #[must_use]
    pub fn with_oidc_config(mut self, oidc_config: HttpOidcConfig) -> Self {
        self.http.oidc = Some(oidc_config);
        self
    }

    /// Sets the CORS configuration of the HttpConfig.
    /// The default CORS configuration is empty resulting in permissive CORS configuration.
    /// Strict CORS must be set explicitly either programmatically or via TOML.
    #[must_use]
    pub fn with_cors_config(mut self, cors_config: HttpCorsConfig) -> Self {
        self.http.cors = Some(cors_config);
        self
    }

    /// Sets the deduplication configuration of the HttpConfig.
    /// The default deduplication configuration None results in no deduplication.
    /// Deduplication must be set explicitly either programmatically or via TOML.
    #[must_use]
    pub fn with_deduplication_config(mut self, dedup_config: HttpDeduplicationConfig) -> Self {
        self.http.deduplication = Some(dedup_config);
        self
    }

    /// Sets the middleware configuration of the HttpConfig.
    /// This approach activates only the specified middlewares.
    #[must_use]
    pub fn with_included_middlewares(mut self, middlewares: Vec<HttpMiddleware>) -> Self {
        self.http.middleware = Some(HttpMiddlewareConfig::Include(middlewares));
        self
    }

    /// Sets the middleware configuration of the HttpConfig.
    /// This approach activates all middlewares except the specified ones.
    #[must_use]
    pub fn with_excluded_middlewares(mut self, middlewares: Vec<HttpMiddleware>) -> Self {
        self.http.middleware = Some(HttpMiddlewareConfig::Exclude(middlewares));
        self
    }

    /// Sets the OpenTelemetry configuration of the LoggingConfig.
    #[cfg(feature = "opentelemetry")]
    #[must_use]
    pub fn with_opentelemetry_config(mut self, otel_config: OpenTelemetryConfig) -> Self {
        self.logging.opentelemetry = Some(otel_config);
        self
    }

    /// Sets the application-specific configuration.
    ///
    /// # Example
    ///
    /// ```rust
    /// use axum_conf::Config;
    /// use serde::Deserialize;
    ///
    /// #[derive(Debug, Clone, Default, Deserialize)]
    /// struct MyConfig { value: i32 }
    ///
    /// let config: Config<MyConfig> = Config::<MyConfig>::default()
    ///     .with_app(MyConfig { value: 42 });
    ///
    /// assert_eq!(config.app.value, 42);
    /// ```
    #[must_use]
    pub fn with_app(mut self, app: T) -> Self {
        self.app = app;
        self
    }

    /// Ensures that the configuration is valid.
    /// Most configuration values are either optional or have sensible defaults.
    /// Some are required and since and here we ensure that those required values
    /// are set.
    pub fn validate(&self) -> Result<()> {
        #[cfg(feature = "postgres")]
        self.database.validate()?;
        self.http.validate()?;
        self.logging.validate()?;
        Ok(())
    }

    ///
    /// Sets up the tracing subscriber for logging based on the LoggingConfig.
    ///
    /// NOTE: This should be called early during startup to ensure logging is configured
    ///       before any log messages are emitted.
    ///
    pub fn setup_tracing(&self) {
        use tracing_subscriber::{EnvFilter, prelude::*};
        let env_filter = EnvFilter::from_default_env();
        match self.logging.format {
            LogFormat::Json => {
                let _ = tracing_subscriber::registry()
                    .with(tracing_subscriber::fmt::layer().json())
                    .with(env_filter)
                    .try_init();
            }
            LogFormat::Default => {
                let _ = tracing_subscriber::registry()
                    .with(tracing_subscriber::fmt::layer())
                    .with(env_filter)
                    .try_init();
            }
            LogFormat::Compact => {
                let _ = tracing_subscriber::registry()
                    .with(tracing_subscriber::fmt::layer().compact())
                    .with(env_filter)
                    .try_init();
            }
            LogFormat::Pretty => {
                let _ = tracing_subscriber::registry()
                    .with(tracing_subscriber::fmt::layer().pretty())
                    .with(env_filter)
                    .try_init();
            }
        }
    }

    /// Sets up tracing with additional customization via a callback.
    ///
    /// The callback receives the pre-configured subscriber (with fmt layer and env filter
    /// applied) and can add additional layers before initialization. This is useful when
    /// you need to add custom layers like OpenTelemetry, file appenders, or custom filters.
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// use tracing_subscriber::layer::SubscriberExt;
    ///
    /// // Add an OpenTelemetry layer
    /// config.setup_tracing_with(|subscriber| {
    ///     subscriber.with(tracing_opentelemetry::layer().with_tracer(tracer))
    /// });
    ///
    /// // Add multiple layers
    /// config.setup_tracing_with(|subscriber| {
    ///     subscriber
    ///         .with(my_file_appender_layer)
    ///         .with(my_custom_filter_layer)
    /// });
    /// ```
    ///
    /// # Note
    ///
    /// This should be called early during startup to ensure logging is configured
    /// before any log messages are emitted.
    pub fn setup_tracing_with<F, S>(&self, customize: F)
    where
        F: FnOnce(TracingBase) -> S,
        S: tracing_subscriber::util::SubscriberInitExt,
    {
        use tracing_subscriber::prelude::*;

        let fmt_layer: Box<dyn Layer<Registry> + Send + Sync> = match self.logging.format {
            LogFormat::Json => Box::new(tracing_subscriber::fmt::layer().json()),
            LogFormat::Default => Box::new(tracing_subscriber::fmt::layer()),
            LogFormat::Compact => Box::new(tracing_subscriber::fmt::layer().compact()),
            LogFormat::Pretty => Box::new(tracing_subscriber::fmt::layer().pretty()),
        };

        let base = tracing_subscriber::registry()
            .with(fmt_layer)
            .with(EnvFilter::from_default_env());

        let _ = customize(base).try_init();
    }

    ///
    /// Builds and returns a Postgres connection pool based on the configuration.
    /// TLS is negotiated by `sqlx` (rustls + ring) using the system root
    /// certificates; the `application_name` is set to the crate package name for
    /// easier identification in the database logs.
    ///
    #[cfg(feature = "postgres")]
    pub fn create_pgpool(&self) -> Result<Pool> {
        //
        let pool_options = PoolOptions::default()
            .min_connections(self.database.min_pool_size as u32)
            .max_connections(self.database.max_pool_size as u32)
            .idle_timeout(self.database.max_idle_time);

        let connect_options = PoolConnectOptions::from_str(&self.database.url)?
            .application_name(env!("CARGO_PKG_NAME"))
            .ssl_mode(sqlx_postgres::PgSslMode::Prefer);

        let pool = pool_options.connect_lazy_with(connect_options);

        Ok(pool)
    }
}

/// The outcome of [`Config::check_toml`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct CheckReport {
    /// How every placeholder resolves against the resolver (no values included).
    pub placeholders: placeholders::DryRunReport,
    /// Whether the document has the shape `Config<T>` expects.
    pub structure: StructureCheck,
}

impl CheckReport {
    /// `true` when the file would load: every placeholder resolves and the
    /// structure is valid.
    #[must_use]
    pub fn is_ok(&self) -> bool {
        self.placeholders.is_ok() && self.structure == StructureCheck::Valid
    }
}

/// The structural part of a [`CheckReport`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum StructureCheck {
    /// The document deserializes (and, when real values were available, validates).
    Valid,
    /// The document does not deserialize or validate; the message says why.
    Invalid(String),
    /// Deserialization failed on a line that holds a placeholder whose real value
    /// was unavailable, so the failure may be caused by the stand-in value (for
    /// example a duration field checked with `"x"`). Give the placeholder a
    /// default, or a type annotation, to make the check conclusive.
    Unverifiable {
        /// 1-based line of the failure, when known.
        line: Option<usize>,
        /// The deserialization error.
        message: String,
    },
}

impl<T> Config<T>
where
    T: DeserializeOwned + Clone + Default,
{
    /// Checks a configuration document without loading it, for tools such as a
    /// `check-config` command or a CI step.
    ///
    /// Every placeholder is resolved with `resolver` (`None` = unset) and reported
    /// in [`CheckReport::placeholders`]; values are never included. The structure
    /// is then checked:
    ///
    /// - when every placeholder resolves, with the **real** values, followed by
    ///   [`Config::validate`];
    /// - otherwise with type-correct **stand-ins** (`0`, `0.0`, `false`, `"x"`, or
    ///   the placeholder's default), so a file can be checked in CI with no
    ///   environment at all. A failure on a line that holds such a stand-in is
    ///   reported as [`StructureCheck::Unverifiable`].
    ///
    /// ```rust
    /// use axum_conf::{Config, config::StructureCheck};
    ///
    /// let text = r#"
    /// [http]
    /// max_payload_size_bytes = "1KiB"
    /// bind_port = {{ PORT:int }}
    /// bind_addr = "{{ ADDR }}"
    /// "#;
    /// let report = Config::<()>::check_toml(text, |_| None);
    /// assert!(!report.is_ok()); // PORT and ADDR are unset...
    /// assert_eq!(report.structure, StructureCheck::Valid); // ...but the shape is right
    /// ```
    pub fn check_toml(text: &str, resolver: impl Fn(&str) -> Option<String>) -> CheckReport {
        Self::check_toml_with(text, resolver, &LoadOptions::default())
    }

    /// Like [`Config::check_toml`], loading with `options`. With
    /// [`LoadOptions::strict`], unknown keys make the structure
    /// [`StructureCheck::Invalid`] (they do not depend on any value).
    pub fn check_toml_with(
        text: &str,
        resolver: impl Fn(&str) -> Option<String>,
        options: &LoadOptions,
    ) -> CheckReport {
        let report = placeholders::dry_run(text, &resolver);

        let structure = if report.is_ok() {
            match placeholders::substitute(text, &resolver) {
                Ok(substituted) => match Self::parse_substituted(&substituted, options) {
                    Ok(config) => match config.validate() {
                        Ok(()) => StructureCheck::Valid,
                        Err(e) => StructureCheck::Invalid(e.to_string()),
                    },
                    // Real values may hold secrets: no source excerpts.
                    Err(e) => StructureCheck::Invalid(e.safe_message()),
                },
                Err(e) => StructureCheck::Invalid(e.to_string()),
            }
        } else {
            match placeholders::substitute_sentinels(text) {
                // Malformed or key-position placeholders: already in the report.
                Err(e) => StructureCheck::Invalid(e.to_string()),
                Ok(substituted) => match Self::parse_substituted(&substituted, options) {
                    Ok(_) => StructureCheck::Valid,
                    Err(load::LoadError::UnknownKeys(keys)) => {
                        StructureCheck::Invalid(keys.to_string())
                    }
                    Err(err) => Self::classify_stand_in_error(&substituted, &report, err, options),
                },
            }
        };

        CheckReport {
            placeholders: report,
            structure,
        }
    }

    /// Decides whether a structural error seen with stand-in values is real or
    /// may be caused by a stand-in.
    fn classify_stand_in_error(
        substituted: &str,
        report: &placeholders::DryRunReport,
        err: load::LoadError,
        options: &LoadOptions,
    ) -> StructureCheck {
        // Section-by-section loading has no source spans; with the app config at
        // the root the plain loader reports the same value errors with spans.
        let message = err.safe_message();
        let toml_err = match err {
            load::LoadError::Toml(e) => Some(e),
            load::LoadError::Section(_) if options.app_section == AppSection::Root => {
                toml::from_str::<Config<T>>(substituted).err()
            }
            _ => None,
        };
        let Some(e) = toml_err else {
            return if report.entries.is_empty() {
                StructureCheck::Invalid(message)
            } else {
                StructureCheck::Unverifiable {
                    line: None,
                    message,
                }
            };
        };
        // Stand-ins never add newlines, so lines line up with the original text.
        let line = e
            .span()
            .map(|span| substituted[..span.start].matches('\n').count() + 1);
        let stand_in_on_line = line.is_some_and(|line| {
            report
                .entries
                .iter()
                .any(|entry| entry.placeholder.line == line)
        });
        if stand_in_on_line {
            StructureCheck::Unverifiable {
                line,
                message: e.message().to_string(),
            }
        } else {
            StructureCheck::Invalid(e.message().to_string())
        }
    }

    /// Parses already-substituted TOML with `options`.
    fn parse_substituted(
        text: &str,
        options: &LoadOptions,
    ) -> std::result::Result<Config<T>, load::LoadError> {
        if !options.is_default() {
            return load::load_sectioned(text, options);
        }
        // The pre-0.9 middleware form (`Include`/`Exclude` directly under
        // [http]) is rewritten into [http.middleware] before the plain,
        // span-preserving parse.
        if (text.contains("Include") || text.contains("Exclude"))
            && let Ok(mut root) = toml::from_str::<toml::Table>(text)
            && load::migrate_legacy_middleware(&mut root)
        {
            let rewritten =
                toml::to_string(&root).map_err(|e| load::LoadError::Section(e.to_string()))?;
            return toml::from_str(&rewritten).map_err(load::LoadError::Toml);
        }
        toml::from_str(text).map_err(load::LoadError::Toml)
    }
}

///
/// Parses a configuration string with references to environment variables
/// into a Config struct by substituting the environment variables and then
/// parsing the resulting TOML.
///
impl<T> FromStr for Config<T>
where
    T: DeserializeOwned + Clone + Default,
{
    type Err = Error;
    fn from_str(s: &str) -> Result<Self> {
        // A single substitution pass: values are never expanded a second time.
        Config::from_toml_with(s, &LoadOptions::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[allow(unused_imports)]
    use crate::ErrorKind;

    #[test]
    fn test_from_toml_substitutes_env_vars_once() {
        unsafe {
            env::set_var("AXC_P2_ADDR", "{{ AXC_P2_OTHER }}");
            env::set_var("AXC_P2_OTHER", "10.0.0.1");
            env::set_var("AXC_P2_PORT", "8081");
        }
        let config: Config = Config::from_toml(
            "[http]\nmax_payload_size_bytes = \"1KiB\"\nbind_addr = \"{{ AXC_P2_ADDR }}\"\nbind_port = {{ AXC_P2_PORT:int }}\n",
        )
        .unwrap();
        // The value is inserted literally, never expanded a second time.
        assert_eq!(config.http.bind_addr, "{{ AXC_P2_OTHER }}");
        assert_eq!(config.http.bind_port, 8081);
        unsafe {
            env::remove_var("AXC_P2_ADDR");
            env::remove_var("AXC_P2_OTHER");
            env::remove_var("AXC_P2_PORT");
        }
    }

    #[test]
    fn test_from_toml_unset_variable_is_an_error() {
        unsafe {
            env::remove_var("AXC_P2_UNSET_A");
            env::remove_var("AXC_P2_UNSET_B");
        }
        let err = Config::<()>::from_toml(
            "[http]\nmax_payload_size_bytes = \"1KiB\"\nbind_addr = \"{{ AXC_P2_UNSET_A }}\"\nbind_port = {{ AXC_P2_UNSET_B }}\n",
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Configuration);
        let message = err.to_string();
        assert!(message.contains("AXC_P2_UNSET_A"), "{message}");
        assert!(message.contains("AXC_P2_UNSET_B"), "{message}");
    }

    #[test]
    fn test_from_toml_default_and_optional() {
        unsafe {
            env::remove_var("AXC_P2_DFLT");
            env::remove_var("AXC_P2_OPT");
        }
        let config: Config = Config::from_toml(
            "[http]\nmax_payload_size_bytes = \"1KiB\"\nbind_addr = \"{{ AXC_P2_DFLT | \"127.0.0.2\" }}\"\nmetrics_route = \"/m{{ AXC_P2_OPT? }}\"\n",
        )
        .unwrap();
        assert_eq!(config.http.bind_addr, "127.0.0.2");
        assert_eq!(config.http.metrics_route, "/m");
    }

    #[test]
    fn test_from_toml_comment_placeholder_is_ignored() {
        unsafe {
            env::remove_var("AXC_P2_COMMENTED");
        }
        // An unset variable in a comment is neither substituted nor an error.
        let config: Config =
            Config::from_toml("# bind_port = {{ AXC_P2_COMMENTED }}\n[http]\nmax_payload_size_bytes = \"1KiB\"\nbind_port = 1234\n")
                .unwrap();
        assert_eq!(config.http.bind_port, 1234);
    }

    #[test]
    fn test_check_toml_without_environment() {
        let text = "[http]\nmax_payload_size_bytes = \"1KiB\"\nbind_port = {{ PORT:int }}\nbind_addr = \"{{ ADDR }}\"\n";
        let report = Config::<()>::check_toml(text, |_| None);
        assert!(!report.is_ok());
        assert_eq!(report.placeholders.errors.missing().count(), 2);
        assert_eq!(report.structure, StructureCheck::Valid);
    }

    #[test]
    fn test_check_toml_with_environment_is_conclusive() {
        let text = "[http]\nmax_payload_size_bytes = \"1KiB\"\nbind_port = {{ PORT:int }}\n";
        let ok = Config::<()>::check_toml(text, |_| Some("8080".into()));
        assert!(ok.is_ok(), "{ok:?}");
        // 70000 is an integer but not a u16: a real structural error.
        let bad = Config::<()>::check_toml(text, |_| Some("70000".into()));
        assert!(
            matches!(bad.structure, StructureCheck::Invalid(_)),
            "{bad:?}"
        );
    }

    #[test]
    fn test_check_toml_reports_unknown_shape_and_unverifiable() {
        // A real structural error away from any placeholder.
        let report = Config::<()>::check_toml(
            "[http]\nmax_payload_size_bytes = \"1KiB\"\nbind_port = \"not a number\"\n",
            |_| None,
        );
        assert!(matches!(report.structure, StructureCheck::Invalid(_)));

        // A duration field checked with the "x" stand-in cannot be verified.
        let report = Config::<()>::check_toml(
            "[http]\nmax_payload_size_bytes = \"1KiB\"\nrequest_timeout = \"{{ TIMEOUT }}\"\n",
            |_| None,
        );
        assert!(
            matches!(
                report.structure,
                StructureCheck::Unverifiable { line: Some(3), .. }
            ),
            "{report:?}"
        );
        // A default makes it conclusive.
        let report = Config::<()>::check_toml(
            "[http]\nmax_payload_size_bytes = \"1KiB\"\nrequest_timeout = \"{{ TIMEOUT | \"5s\" }}\"\n",
            |_| None,
        );
        assert!(report.is_ok(), "{report:?}");
    }

    #[test]
    fn test_check_toml_never_reports_values() {
        let text = "[http]\nmax_payload_size_bytes = \"1KiB\"\nbind_port = {{ PORT }}\n";
        let report = Config::<()>::check_toml(text, |_| Some("SECRET".into()));
        assert!(!format!("{report:?}").contains("SECRET"));
        let text = "[http]\nmax_payload_size_bytes = \"1KiB\"\nbind_addr = {{ ADDR:str }}\nbind_port = \"oops\"\n";
        let report = Config::<()>::check_toml(text, |_| Some("SECRET".into()));
        assert!(matches!(report.structure, StructureCheck::Invalid(_)));
        assert!(!format!("{report:?}").contains("SECRET"), "{report:?}");
    }

    #[test]
    fn test_documented_middleware_table_is_honoured() {
        // Before 0.9 `[http.middleware]` was silently ignored (the field was flattened).
        let config: Config = Config::from_toml(
            "[http]\nmax_payload_size_bytes = \"1KiB\"\n[http.middleware]\nexclude = [\"rate-limiting\"]\n",
        )
        .unwrap();
        assert!(matches!(
            config.http.middleware,
            Some(HttpMiddlewareConfig::Exclude(ref v)) if v == &[HttpMiddleware::RateLimiting]
        ));
        let config: Config = Config::from_toml(
            "[http]\nmax_payload_size_bytes = \"1KiB\"\n[http.middleware]\ninclude = [\"logging\"]\n",
        )
        .unwrap();
        assert!(matches!(
            config.http.middleware,
            Some(HttpMiddlewareConfig::Include(_))
        ));
    }

    #[test]
    fn test_legacy_middleware_form_still_loads() {
        let config: Config = Config::from_toml(
            "[http]\nmax_payload_size_bytes = \"1KiB\"\nExclude = [\"rate-limiting\"]\n",
        )
        .unwrap();
        assert!(matches!(
            config.http.middleware,
            Some(HttpMiddlewareConfig::Exclude(ref v)) if v == &[HttpMiddleware::RateLimiting]
        ));
    }

    #[test]
    fn test_from_toml_with_strict_rejects_typos() {
        let err = Config::<()>::from_toml_with(
            "[http]\nmax_payload_size_bytes = \"1KiB\"\nbind_prot = 80\n",
            &LoadOptions::strict(),
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Configuration);
        assert!(
            err.to_string()
                .contains("http.bind_prot (did you mean `bind_port`?)")
        );
        // The lenient default still ignores it.
        assert!(
            Config::<()>::from_toml("[http]\nmax_payload_size_bytes = \"1KiB\"\nbind_prot = 80\n")
                .is_ok()
        );
    }

    #[test]
    fn test_check_toml_with_strict_reports_unknown_keys_without_env() {
        let text = "[http]\nmax_payload_size_bytes = \"1KiB\"\nbind_port = {{ PORT:int }}\nbind_prot = 1\n";
        let report = Config::<()>::check_toml_with(text, |_| None, &LoadOptions::strict());
        match &report.structure {
            StructureCheck::Invalid(message) => assert!(message.contains("bind_prot"), "{message}"),
            other => panic!("{other:?}"),
        }
        let report = Config::<()>::check_toml_with(
            "[http]\nmax_payload_size_bytes = \"1KiB\"\nbind_port = {{ PORT:int }}\n",
            |_| None,
            &LoadOptions::strict(),
        );
        assert_eq!(report.structure, StructureCheck::Valid);
    }

    #[test]
    fn test_config_from_str_valid() {
        unsafe {
            env::set_var("DATABASE_URL", "postgres://localhost/test");
        }

        let config_str = r#"
[database]
url = "{{ DATABASE_URL }}"
max_pool_size = 10

[http]
bind_addr = "0.0.0.0"
bind_port = 8080
max_payload_size_bytes = "1MB"
max_requests_per_sec = 5000

[http.oidc]
issuer_url = "https://keycloak.my-app.aws/realms/my-app"
client_id = "one-environment-pkce"
client_secret = "test"
realm = "my-app"

[logging]
format = "json"
        "#;

        let config = config_str.parse::<Config>();
        eprintln!("{:?}", config);
        assert!(config.is_ok());

        let config = config.unwrap();
        #[cfg(feature = "postgres")]
        assert_eq!(config.database.url, "postgres://localhost/test");
        assert_eq!(config.http.bind_addr, "0.0.0.0");
        assert_eq!(config.http.bind_port, 8080);

        unsafe {
            env::remove_var("DATABASE_URL");
        }
    }

    #[test]
    fn test_config_from_str_invalid_toml() {
        let invalid_config = "this is not valid toml";
        let result = invalid_config.parse::<Config>();
        assert!(result.is_err());
    }

    #[test]
    #[cfg(feature = "postgres")]
    fn test_config_from_str_missing_required_fields() {
        // Test that validation catches missing required fields
        // In this case, an empty database URL should fail validation
        let incomplete_config = r#"
[database]
url = "postgres://localhost/test"

[http]
max_payload_size_bytes = "1KiB"
        "#;

        let result = incomplete_config.parse::<Config>();
        assert!(result.is_ok()); // Parsing should succeed with valid values

        // Now test with an empty database URL - validation should fail
        let mut config = result.unwrap();
        config.database.url = "".to_string();
        assert!(config.validate().is_err());
    }

    #[test]
    fn test_config_builder_matches_toml_equivalent() {
        // Build a configuration using builder methods
        let builder_config = Config::new()
            .with_bind_addr("0.0.0.0")
            .with_bind_port(8080)
            .with_max_concurrent_requests(2048)
            .with_request_timeout(Duration::from_secs(30))
            .with_max_payload_size_bytes(2 * 1024 * 1024) // 2 MiB
            .with_compression(true)
            .with_trim_trailing_slash(false)
            .with_liveness_route("/health")
            .with_readiness_route("/ready")
            .with_metrics_route("/prometheus")
            .with_log_format(LogFormat::Compact);

        #[cfg(feature = "postgres")]
        let builder_config = builder_config
            .with_pg_url("postgres://user:pass@localhost:5432/mydb")
            .with_pg_max_pool_size(20)
            .with_pg_max_idle_time(Duration::from_secs(300));

        // Create an equivalent configuration from TOML
        let toml_str = r#"
[http]
bind_addr = "0.0.0.0"
bind_port = 8080
max_concurrent_requests = 2048
request_timeout = "30s"
max_payload_size_bytes = "2MiB"
support_compression = true
trim_trailing_slash = false
liveness_route = "/health"
readiness_route = "/ready"
metrics_route = "/prometheus"

[http.oidc]
issuer_url = "http://localhost:8080"
client_id = "test"
client_secret = "test"
realm = "test"

[database]
url = "postgres://user:pass@localhost:5432/mydb"
max_pool_size = 20
max_idle_time = "300s"

[logging]
format = "compact"
        "#;

        let toml_config: Config = toml_str.parse().expect("Failed to parse TOML config");

        // Compare HTTP configuration
        assert_eq!(builder_config.http.bind_addr, toml_config.http.bind_addr);
        assert_eq!(builder_config.http.bind_port, toml_config.http.bind_port);
        assert_eq!(
            builder_config.http.max_concurrent_requests,
            toml_config.http.max_concurrent_requests
        );
        assert_eq!(
            builder_config.http.request_timeout,
            toml_config.http.request_timeout
        );
        assert_eq!(
            builder_config.http.max_payload_size_bytes.as_u64(),
            toml_config.http.max_payload_size_bytes.as_u64()
        );
        assert_eq!(
            builder_config.http.support_compression,
            toml_config.http.support_compression
        );
        assert_eq!(
            builder_config.http.trim_trailing_slash,
            toml_config.http.trim_trailing_slash
        );
        assert_eq!(
            builder_config.http.liveness_route,
            toml_config.http.liveness_route
        );
        assert_eq!(
            builder_config.http.readiness_route,
            toml_config.http.readiness_route
        );
        assert_eq!(
            builder_config.http.metrics_route,
            toml_config.http.metrics_route
        );

        // Compare database configuration (if postgres feature is enabled)
        #[cfg(feature = "postgres")]
        {
            assert_eq!(builder_config.database.url, toml_config.database.url);
            assert_eq!(
                builder_config.database.max_pool_size,
                toml_config.database.max_pool_size
            );
            assert_eq!(
                builder_config.database.max_idle_time,
                toml_config.database.max_idle_time
            );
        }

        // Compare logging configuration
        assert!(matches!(builder_config.logging.format, LogFormat::Compact));
        assert!(matches!(toml_config.logging.format, LogFormat::Compact));
    }

    #[test]
    fn test_config_builder_chaining() {
        // Test that builder methods can be chained fluently
        let config = Config::new()
            .with_bind_addr("127.0.0.1")
            .with_bind_port(3000)
            .with_compression(true)
            .with_log_format(LogFormat::Json);

        assert_eq!(config.http.bind_addr, "127.0.0.1");
        assert_eq!(config.http.bind_port, 3000);
        assert_eq!(config.http.full_bind_addr(), "127.0.0.1:3000");
        assert!(config.http.support_compression);
        assert!(matches!(config.logging.format, LogFormat::Json));
    }

    #[test]
    fn test_config_builder_partial_configuration() {
        // Build from an all-defaults config parsed directly from TOML (no file,
        // no `RUST_ENV`) so the "defaults remain" assertions are deterministic
        // regardless of the ambient environment.
        let config = Config::<()>::from_toml("")
            .expect("empty TOML yields an all-defaults config")
            .with_bind_port(9000)
            .with_max_concurrent_requests(500);

        // Check overridden values
        assert_eq!(config.http.bind_port, 9000);
        assert_eq!(config.http.max_concurrent_requests, 500);

        // Check that defaults remain for non-overridden values
        assert_eq!(config.http.bind_addr, "0.0.0.0");
        assert_eq!(config.http.full_bind_addr(), "0.0.0.0:9000");
        assert_eq!(config.http.liveness_route, "/live");
        assert_eq!(config.http.readiness_route, "/ready");
    }

    #[test]
    fn test_load_from_env_named_file() {
        // Exercise the environment-name → config-file resolution that
        // `from_rust_env` delegates to, *without* mutating the process-global
        // `RUST_ENV` (which races with parallel tests that read it via
        // `Config::new()`/`default()`).
        let ok = Config::<()>::from_toml_file("test");
        assert!(
            ok.is_ok(),
            "Expected config/test.toml to load successfully: {:?}",
            ok.err()
        );
        // `is_production` is derived from the environment name; "test" is not production.
        assert!(
            !ok.unwrap().is_production,
            "the 'test' environment must not be treated as production"
        );

        let missing = Config::<()>::from_toml_file("__nonexistent_env__");
        assert!(
            missing.is_err(),
            "Expected an error when the config file does not exist"
        );
    }

    #[test]
    #[cfg(feature = "postgres")]
    fn test_validate_empty_database_url() {
        let mut config = Config::new();
        config.database.url = "".to_string();

        let result = config.validate();
        assert!(
            result.is_err(),
            "Expected validation to fail with empty database URL"
        );

        let err = result.unwrap_err();
        assert_eq!(
            err.kind(),
            ErrorKind::Database,
            "Expected ErrorKind::Database for empty database URL, got {:?}",
            err
        );
    }

    #[test]
    #[cfg(feature = "keycloak")]
    fn test_validate_oidc_empty_issuer_url() {
        use crate::config::http::HttpOidcConfig;
        use crate::utils::Sensitive;

        let mut config = Config::new();
        config.http.oidc = Some(HttpOidcConfig {
            issuer_url: "".to_string(),
            realm: "test".to_string(),
            audiences: vec![],
            client_id: "test-client".to_string(),
            client_secret: Sensitive::from("test-secret"),
            ..Default::default()
        });

        let result = config.validate();
        assert!(
            result.is_err(),
            "Expected validation to fail with empty OIDC issuer_url"
        );
    }

    #[test]
    #[cfg(feature = "keycloak")]
    fn test_validate_oidc_empty_client_id() {
        use crate::config::http::HttpOidcConfig;
        use crate::utils::Sensitive;

        let mut config = Config::new();
        config.http.oidc = Some(HttpOidcConfig {
            issuer_url: "https://example.com".to_string(),
            realm: "test".to_string(),
            audiences: vec![],
            client_id: "".to_string(),
            client_secret: Sensitive::from("test-secret"),
            ..Default::default()
        });

        let result = config.validate();
        assert!(
            result.is_err(),
            "Expected validation to fail with empty OIDC client_id"
        );
    }

    #[test]
    #[cfg(feature = "keycloak")]
    fn test_validate_oidc_empty_client_secret() {
        use crate::config::http::HttpOidcConfig;
        use crate::utils::Sensitive;

        let mut config = Config::new();
        config.http.oidc = Some(HttpOidcConfig {
            issuer_url: "https://example.com".to_string(),
            realm: "test".to_string(),
            audiences: vec![],
            client_id: "test-client".to_string(),
            client_secret: Sensitive::from(""),
            ..Default::default()
        });

        let result = config.validate();
        assert!(
            result.is_err(),
            "Expected validation to fail with empty OIDC client_secret"
        );
    }

    #[test]
    fn test_validate_static_dir_fallback_cannot_be_protected() {
        use crate::config::http::{StaticDirConfig, StaticDirRoute};

        let mut config = Config::new();
        config.http.directories = vec![StaticDirConfig {
            directory: "./dist".to_string(),
            route: StaticDirRoute::Fallback(true),
            protected: true,
            cache_max_age: None,
        }];

        let result = config.validate();
        assert!(
            result.is_err(),
            "Expected validation to fail when fallback directory is protected"
        );
    }

    #[test]
    fn test_validate_static_dir_with_route_can_be_protected() {
        use crate::config::http::{StaticDirConfig, StaticDirRoute};

        let mut config = Config::new();
        #[cfg(feature = "postgres")]
        {
            config.database.url = "postgres://localhost/test".to_string();
        }
        config.http.directories = vec![StaticDirConfig {
            directory: "./protected".to_string(),
            route: StaticDirRoute::Route("/downloads".to_string()),
            protected: true,
            cache_max_age: None,
        }];

        let result = config.validate();
        assert!(
            result.is_ok(),
            "Expected validation to succeed when non-fallback directory is protected"
        );
    }

    #[test]
    fn test_validate_static_dir_fallback_not_protected() {
        use crate::config::http::{StaticDirConfig, StaticDirRoute};

        let mut config = Config::new();
        #[cfg(feature = "postgres")]
        {
            config.database.url = "postgres://localhost/test".to_string();
        }
        config.http.directories = vec![StaticDirConfig {
            directory: "./dist".to_string(),
            route: StaticDirRoute::Fallback(true),
            protected: false,
            cache_max_age: None,
        }];

        let result = config.validate();
        assert!(
            result.is_ok(),
            "Expected validation to succeed when fallback directory is not protected"
        );
    }

    #[test]
    #[cfg(feature = "keycloak")]
    fn test_validate_valid_oidc_config() {
        use crate::config::http::HttpOidcConfig;
        use crate::utils::Sensitive;

        let mut config = Config::new();
        #[cfg(feature = "postgres")]
        {
            config.database.url = "postgres://localhost/test".to_string();
        }
        config.http.oidc = Some(HttpOidcConfig {
            issuer_url: "https://keycloak.example.com".to_string(),
            realm: "test-realm".to_string(),
            audiences: vec!["api".to_string()],
            client_id: "test-client".to_string(),
            client_secret: Sensitive::from("test-secret"),
            ..Default::default()
        });

        let result = config.validate();
        assert!(
            result.is_ok(),
            "Expected validation to succeed with valid OIDC config"
        );
    }

    #[test]
    #[cfg(feature = "postgres")]
    fn test_validate_valid_database_config() {
        let mut config = Config::new();
        config.database.url = "postgres://user:pass@localhost:5432/mydb".to_string();

        let result = config.validate();
        assert!(
            result.is_ok(),
            "Expected validation to succeed with valid database URL"
        );
    }

    #[test]
    fn test_validate_empty_config() {
        let config = Config::new();
        // Default config may or may not validate depending on feature flags
        // With postgres feature, default might have empty DB URL which would fail
        #[cfg(feature = "postgres")]
        {
            // Default database URL comes from DATABASE_URL env var or empty string
            // If it's empty, validation should fail
            if config.database.url.is_empty() {
                assert!(config.validate().is_err());
            }
        }
        #[cfg(not(feature = "postgres"))]
        {
            // Without postgres feature, default config should validate
            assert!(config.validate().is_ok());
        }
    }

    #[test]
    fn test_validate_multiple_static_dirs() {
        use crate::config::http::{StaticDirConfig, StaticDirRoute};

        let mut config = Config::new();
        #[cfg(feature = "postgres")]
        {
            config.database.url = "postgres://localhost/test".to_string();
        }
        config.http.directories = vec![
            StaticDirConfig {
                directory: "./public".to_string(),
                route: StaticDirRoute::Route("/static".to_string()),
                protected: false,
                cache_max_age: Some(3600),
            },
            StaticDirConfig {
                directory: "./downloads".to_string(),
                route: StaticDirRoute::Route("/downloads".to_string()),
                protected: true,
                cache_max_age: None,
            },
        ];

        let result = config.validate();
        assert!(
            result.is_ok(),
            "Expected validation to succeed with multiple valid static directories"
        );
    }

    #[test]
    #[cfg(feature = "postgres")]
    fn test_validate_invalid_database_url_format() {
        let mut config = Config::new();
        config.database.url = "not-a-valid-url".to_string();

        let result = config.validate();
        assert!(
            result.is_err(),
            "Expected validation to fail with malformed database URL"
        );

        let err = result.unwrap_err();
        assert_eq!(
            err.kind(),
            ErrorKind::Database,
            "Expected ErrorKind::Database for invalid URL format, got {:?}",
            err
        );
    }

    #[test]
    #[cfg(feature = "postgres")]
    fn test_validate_database_url_whitespace_only() {
        let mut config = Config::new();
        config.database.url = "   ".to_string();

        let result = config.validate();
        assert!(
            result.is_err(),
            "Expected validation to fail with whitespace-only database URL"
        );

        let err = result.unwrap_err();
        assert_eq!(
            err.kind(),
            ErrorKind::Database,
            "Expected ErrorKind::Database for whitespace-only URL, got {:?}",
            err
        );
    }

    #[test]
    #[cfg(feature = "postgres")]
    fn test_validate_database_zero_pool_size() {
        let mut config = Config::new();
        config.database.url = "postgres://localhost/test".to_string();
        config.database.max_pool_size = 0;

        let result = config.validate();
        assert!(
            result.is_err(),
            "Expected validation to fail with zero pool size"
        );

        let err = result.unwrap_err();
        assert_eq!(
            err.kind(),
            ErrorKind::Database,
            "Expected ErrorKind::Database for zero pool size, got {:?}",
            err
        );
    }

    #[test]
    #[cfg(feature = "postgres")]
    fn test_database_config_error_contains_helpful_message() {
        let mut config = Config::new();
        config.database.url = "".to_string();

        let result = config.validate();
        let err = result.unwrap_err();

        // Verify the error message contains actionable guidance
        let error_message = err.to_string();
        assert!(
            error_message.contains("DATABASE_URL") || error_message.contains("[database]"),
            "Error message should contain configuration guidance, got: {}",
            error_message
        );
    }

    #[test]
    #[cfg(feature = "keycloak")]
    fn test_validate_oidc_invalid_issuer_url() {
        use crate::config::http::HttpOidcConfig;
        use crate::utils::Sensitive;

        let mut config = Config::new();
        #[cfg(feature = "postgres")]
        {
            config.database.url = "postgres://localhost/test".to_string();
        }
        config.http.oidc = Some(HttpOidcConfig {
            issuer_url: "not a valid url".to_string(),
            realm: "test".to_string(),
            audiences: vec![],
            client_id: "test-client".to_string(),
            client_secret: Sensitive::from("test-secret"),
            ..Default::default()
        });

        let result = config.validate();
        assert!(
            result.is_err(),
            "Expected validation to fail with invalid OIDC issuer URL"
        );
    }

    #[test]
    #[cfg(feature = "keycloak")]
    fn test_validate_oidc_whitespace_client_id() {
        use crate::config::http::HttpOidcConfig;
        use crate::utils::Sensitive;

        let mut config = Config::new();
        #[cfg(feature = "postgres")]
        {
            config.database.url = "postgres://localhost/test".to_string();
        }
        config.http.oidc = Some(HttpOidcConfig {
            issuer_url: "https://example.com".to_string(),
            realm: "test".to_string(),
            audiences: vec![],
            client_id: "   ".to_string(),
            client_secret: Sensitive::from("test-secret"),
            ..Default::default()
        });

        let result = config.validate();
        assert!(
            result.is_err(),
            "Expected validation to fail with whitespace-only client_id"
        );
    }

    #[test]
    fn test_validate_static_dir_empty_directory_path() {
        use crate::config::http::{StaticDirConfig, StaticDirRoute};

        let mut config = Config::new();
        #[cfg(feature = "postgres")]
        {
            config.database.url = "postgres://localhost/test".to_string();
        }
        config.http.directories = vec![StaticDirConfig {
            directory: "".to_string(),
            route: StaticDirRoute::Route("/static".to_string()),
            protected: false,
            cache_max_age: None,
        }];

        let result = config.validate();
        assert!(
            result.is_err(),
            "Expected validation to fail with empty directory path"
        );
    }

    #[test]
    fn test_validate_static_dir_empty_route_path() {
        use crate::config::http::{StaticDirConfig, StaticDirRoute};

        let mut config = Config::new();
        #[cfg(feature = "postgres")]
        {
            config.database.url = "postgres://localhost/test".to_string();
        }
        config.http.directories = vec![StaticDirConfig {
            directory: "./public".to_string(),
            route: StaticDirRoute::Route("".to_string()),
            protected: false,
            cache_max_age: None,
        }];

        let result = config.validate();
        assert!(
            result.is_err(),
            "Expected validation to fail with empty route path"
        );
    }

    #[test]
    fn test_validate_static_dir_multiple_fallbacks() {
        use crate::config::http::{StaticDirConfig, StaticDirRoute};

        let mut config = Config::new();
        #[cfg(feature = "postgres")]
        {
            config.database.url = "postgres://localhost/test".to_string();
        }
        config.http.directories = vec![
            StaticDirConfig {
                directory: "./dist1".to_string(),
                route: StaticDirRoute::Fallback(true),
                protected: false,
                cache_max_age: None,
            },
            StaticDirConfig {
                directory: "./dist2".to_string(),
                route: StaticDirRoute::Fallback(true),
                protected: false,
                cache_max_age: None,
            },
        ];

        let result = config.validate();
        assert!(
            result.is_err(),
            "Expected validation to fail with multiple fallback directories"
        );
    }

    #[test]
    fn test_validate_static_dir_negative_cache_max_age() {
        use crate::config::http::{StaticDirConfig, StaticDirRoute};

        let mut config = Config::new();
        #[cfg(feature = "postgres")]
        {
            config.database.url = "postgres://localhost/test".to_string();
        }
        // Note: cache_max_age is u32, so we can't directly test negative values
        // But we can test with Some(0) which might be considered invalid
        config.http.directories = vec![StaticDirConfig {
            directory: "./public".to_string(),
            route: StaticDirRoute::Route("/static".to_string()),
            protected: false,
            cache_max_age: Some(0),
        }];

        let result = config.validate();
        // cache_max_age of 0 is actually valid (means no caching)
        assert!(
            result.is_ok(),
            "cache_max_age of 0 should be valid (no caching)"
        );
    }

    #[test]
    fn test_validate_bind_port_zero() {
        let mut config = Config::new();
        #[cfg(feature = "postgres")]
        {
            config.database.url = "postgres://localhost/test".to_string();
        }
        config.http.bind_port = 0;

        let result = config.validate();
        // Port 0 means OS will assign a random port, which is valid
        assert!(
            result.is_ok(),
            "Port 0 should be valid (OS assigns random port)"
        );
    }

    #[test]
    fn test_validate_empty_bind_addr() {
        let mut config = Config::new();
        #[cfg(feature = "postgres")]
        {
            config.database.url = "postgres://localhost/test".to_string();
        }
        config.http.bind_addr = "".to_string();

        let result = config.validate();
        assert!(
            result.is_err(),
            "Expected validation to fail with empty bind address"
        );
    }

    #[test]
    fn test_validate_invalid_bind_addr_format() {
        let mut config = Config::new();
        #[cfg(feature = "postgres")]
        {
            config.database.url = "postgres://localhost/test".to_string();
        }
        config.http.bind_addr = "not-an-ip-address".to_string();

        let result = config.validate();
        assert!(
            result.is_err(),
            "Expected validation to fail with invalid bind address format"
        );
    }

    #[test]
    fn test_validate_max_concurrent_requests_zero() {
        let mut config = Config::new();
        #[cfg(feature = "postgres")]
        {
            config.database.url = "postgres://localhost/test".to_string();
        }
        config.http.max_concurrent_requests = 0;

        let result = config.validate();
        assert!(
            result.is_err(),
            "Expected validation to fail with zero max_concurrent_requests"
        );
    }

    #[test]
    fn test_validate_conflicting_middleware_config() {
        use crate::config::http::HttpMiddlewareConfig;

        let mut config = Config::new();
        #[cfg(feature = "postgres")]
        {
            config.database.url = "postgres://localhost/test".to_string();
        }
        // Setting middleware to Include with empty vec might be considered invalid
        config.http.middleware = Some(HttpMiddlewareConfig::Include(vec![]));

        let result = config.validate();
        // Empty include list is actually valid - it means no middlewares
        assert!(
            result.is_ok(),
            "Empty include list should be valid (no middlewares enabled)"
        );
    }

    #[test]
    fn test_validate_cors_empty_allowed_origins() {
        use crate::config::http::HttpCorsConfig;

        let mut config = Config::new();
        #[cfg(feature = "postgres")]
        {
            config.database.url = "postgres://localhost/test".to_string();
        }
        config.http.cors = Some(HttpCorsConfig::default().with_allowed_origins(vec![]));

        let result = config.validate();
        // Empty allowed origins defaults to permissive CORS (allow all)
        assert!(
            result.is_ok(),
            "Empty allowed_origins should be valid (defaults to permissive)"
        );
    }

    // ========================================================================
    // Tests for generic/extensible configuration
    // ========================================================================

    #[test]
    fn test_generic_config_parse_with_custom_type() {
        use serde::Deserialize;

        #[derive(Debug, Clone, Default, Deserialize)]
        struct AppSettings {
            #[serde(default)]
            api_key: String,
            #[serde(default)]
            feature_enabled: bool,
        }

        // Root-level custom fields must come BEFORE section headers in TOML
        let toml_str = r#"
api_key = "my-secret-key"
feature_enabled = true

[http]
bind_port = 3000
max_payload_size_bytes = "1KiB"
"#;

        let config: Config<AppSettings> = toml_str.parse().expect("Should parse");
        assert_eq!(config.app.api_key, "my-secret-key");
        assert!(config.app.feature_enabled);
        assert_eq!(config.http.bind_port, 3000);
    }

    #[test]
    fn test_generic_config_default_with_custom_type() {
        use serde::Deserialize;

        #[derive(Debug, Clone, Deserialize)]
        struct AppSettings {
            #[serde(default = "default_api_key")]
            api_key: String,
        }

        fn default_api_key() -> String {
            "default-key".to_string()
        }

        impl Default for AppSettings {
            fn default() -> Self {
                Self {
                    api_key: default_api_key(),
                }
            }
        }

        // Parse without the custom field - should use default
        let toml_str = r#"
[http]
bind_port = 3000
max_payload_size_bytes = "1KiB"
"#;

        let config: Config<AppSettings> = toml_str.parse().expect("Should parse");
        assert_eq!(config.app.api_key, "default-key");
    }

    #[test]
    fn test_generic_config_with_app_builder() {
        use serde::Deserialize;

        #[derive(Debug, Clone, Default, Deserialize)]
        struct AppSettings {
            value: i32,
        }

        let config: Config<AppSettings> = Config::default().with_app(AppSettings { value: 42 });
        assert_eq!(config.app.value, 42);
    }

    #[test]
    fn test_config_new_creates_unit_config() {
        // `Config::new()` resolves a config file from `RUST_ENV`, so only assert
        // the environment-independent invariant here: the app config is the unit
        // type. Default field values are covered deterministically by
        // `test_config_builder_partial_configuration` (which builds from
        // `from_toml`, not the ambient environment).
        let config = Config::new();
        assert_eq!(config.app, ());
    }

    #[test]
    fn test_generic_config_flattens_custom_fields() {
        use serde::Deserialize;

        #[derive(Debug, Clone, Default, Deserialize, PartialEq)]
        struct CustomConfig {
            #[serde(default)]
            custom_field: String,
            #[serde(default)]
            another_field: u32,
        }

        // Root-level fields must come BEFORE section headers in TOML
        let toml_str = r#"
custom_field = "custom_value"
another_field = 123

[http]
bind_port = 8080
max_payload_size_bytes = "1KiB"
"#;

        let config: Config<CustomConfig> = toml_str.parse().expect("Should parse");
        assert_eq!(config.app.custom_field, "custom_value");
        assert_eq!(config.app.another_field, 123);
    }

    // ========================================================================
    // Property-based tests for config parsing
    // ========================================================================

    mod proptest_config {
        use super::*;
        use proptest::prelude::*;

        proptest! {
            /// Valid bind addresses should parse and validate
            #[test]
            fn valid_bind_addr_parses(
                a in 0u8..=255,
                b in 0u8..=255,
                c in 0u8..=255,
                d in 0u8..=255
            ) {
                let addr = format!("{a}.{b}.{c}.{d}");
                let toml_str = format!(
                    r#"
[http]
bind_addr = "{addr}"
bind_port = 3000
max_payload_size_bytes = "1KiB"
"#
                );

                let config: std::result::Result<Config, _> = toml_str.parse();
                prop_assert!(config.is_ok(), "Valid IP should parse");

                let config = config.unwrap();
                prop_assert_eq!(config.http.bind_addr, addr);
            }

            /// Valid port numbers should parse
            #[test]
            fn valid_port_parses(port in 0u16..=65535) {
                let toml_str = format!(
                    r#"
[http]
bind_addr = "127.0.0.1"
bind_port = {port}
max_payload_size_bytes = "1KiB"
"#
                );

                let config: std::result::Result<Config, _> = toml_str.parse();
                prop_assert!(config.is_ok(), "Valid port should parse");

                let config = config.unwrap();
                prop_assert_eq!(config.http.bind_port, port);
            }

            /// Valid max_concurrent_requests should parse and validate
            #[test]
            fn valid_max_concurrent_parses(max in 1u32..10000) {
                let toml_str = format!(
                    r#"
[http]
bind_addr = "127.0.0.1"
bind_port = 3000
max_concurrent_requests = {max}
max_payload_size_bytes = "1KiB"
"#
                );

                let config: std::result::Result<Config, _> = toml_str.parse();
                prop_assert!(config.is_ok(), "Valid max_concurrent_requests should parse");

                let config = config.unwrap();
                prop_assert_eq!(config.http.max_concurrent_requests, max);

                // Should also validate successfully
                #[cfg(feature = "postgres")]
                let config = Config {
                    database: DatabaseConfig {
                        url: "postgres://localhost/test".into(),
                        ..config.database
                    },
                    ..config
                };

                prop_assert!(config.validate().is_ok());
            }

            /// Zero max_concurrent_requests should fail validation
            #[test]
            fn zero_max_concurrent_fails_validation(_dummy in 0..1) {
                let toml_str = r#"
[http]
bind_addr = "127.0.0.1"
bind_port = 3000
max_concurrent_requests = 0
max_payload_size_bytes = "1KiB"
"#;

                let config: std::result::Result<Config, _> = toml_str.parse();
                prop_assert!(config.is_ok(), "TOML should parse even with 0");

                #[allow(unused_mut)]
                let mut config = config.unwrap();

                #[cfg(feature = "postgres")]
                {
                    config.database.url = "postgres://localhost/test".into();
                }

                prop_assert!(config.validate().is_err(), "Validation should fail with 0");
            }

            /// Valid byte sizes should parse correctly
            #[test]
            fn valid_byte_sizes_parse(size in 1u64..1_000_000) {
                let toml_str = format!(
                    r#"
[http]
bind_addr = "127.0.0.1"
bind_port = 3000
max_payload_size_bytes = "{size}"
"#
                );

                let config: std::result::Result<Config, _> = toml_str.parse();
                prop_assert!(config.is_ok(), "Valid byte size should parse");

                let config = config.unwrap();
                prop_assert_eq!(config.http.max_payload_size_bytes.as_u64(), size);
            }

            /// Config with all valid fields should validate
            #[test]
            fn complete_valid_config_validates(
                port in 1024u16..49151,
                max_concurrent in 1u32..10000,
                max_requests_per_sec in 1u32..10000
            ) {
                let toml_str = format!(
                    r#"
[http]
bind_addr = "127.0.0.1"
bind_port = {port}
max_concurrent_requests = {max_concurrent}
max_requests_per_sec = {max_requests_per_sec}
max_payload_size_bytes = "1MiB"

[database]
url = "postgres://test:test@localhost:5432/test"
max_pool_size = 5

[logging]
format = "json"
"#
                );

                let config: std::result::Result<Config, _> = toml_str.parse();
                prop_assert!(config.is_ok(), "Valid config should parse");

                let config = config.unwrap();
                prop_assert!(config.validate().is_ok(), "Valid config should validate");
            }

            /// API version defaults should be respected
            #[test]
            fn default_api_version_respected(version in 1u32..100) {
                let toml_str = format!(
                    r#"
[http]
bind_addr = "127.0.0.1"
bind_port = 3000
max_payload_size_bytes = "1KiB"
default_api_version = {version}
"#
                );

                let config: std::result::Result<Config, _> = toml_str.parse();
                prop_assert!(config.is_ok());

                let config = config.unwrap();
                prop_assert_eq!(config.http.default_api_version, version);
            }
        }

        #[cfg(feature = "postgres")]
        proptest! {
            /// Valid database URLs should parse and validate
            #[test]
            fn valid_database_url_validates(
                user in "[a-z]{1,10}",
                pass in "[a-z]{1,10}",
                host in "[a-z]{1,10}",
                port in 1024u16..49151,
                db in "[a-z]{1,10}"
            ) {
                let url = format!("postgres://{user}:{pass}@{host}:{port}/{db}");
                let toml_str = format!(
                    r#"
[database]
url = "{url}"
max_pool_size = 5

[http]
bind_addr = "127.0.0.1"
bind_port = 3000
max_payload_size_bytes = "1KiB"
"#
                );

                let config: std::result::Result<Config, _> = toml_str.parse();
                prop_assert!(config.is_ok(), "Valid database config should parse");

                let config = config.unwrap();
                prop_assert!(config.validate().is_ok(), "Valid database config should validate");
            }

            /// Invalid database URL schemes should fail validation
            #[test]
            fn invalid_database_scheme_fails(scheme in "[a-z]{3,8}") {
                // Skip if it happens to be postgres/postgresql
                prop_assume!(!scheme.starts_with("postgres"));

                let url = format!("{scheme}://user:pass@localhost:5432/db");
                let toml_str = format!(
                    r#"
[database]
url = "{url}"
max_pool_size = 5

[http]
bind_addr = "127.0.0.1"
bind_port = 3000
max_payload_size_bytes = "1KiB"
"#
                );

                let config: std::result::Result<Config, _> = toml_str.parse();
                prop_assert!(config.is_ok(), "TOML should parse even with invalid scheme");

                let config = config.unwrap();
                prop_assert!(config.validate().is_err(), "Invalid scheme should fail validation");
            }

            /// Zero pool size should fail validation
            #[test]
            fn zero_pool_size_fails(_dummy in 0..1) {
                let toml_str = r#"
[database]
url = "postgres://localhost/test"
max_pool_size = 0

[http]
bind_addr = "127.0.0.1"
bind_port = 3000
max_payload_size_bytes = "1KiB"
"#;

                let config: std::result::Result<Config, _> = toml_str.parse();
                prop_assert!(config.is_ok(), "TOML should parse");

                let config = config.unwrap();
                prop_assert!(config.validate().is_err(), "Zero pool size should fail");
            }
        }
    }
}
