//! Observability middleware: logging, metrics, and OpenTelemetry tracing.

use super::router::FluentRouter;
use crate::{HttpMiddleware, LogQuery};

use {axum::body::Body, http::Request, tower_http::trace::TraceLayer as TowerHTTPLayer};

#[cfg(feature = "metrics")]
use axum_prometheus::PrometheusMetricLayerBuilder;

#[cfg(feature = "opentelemetry")]
use {
    crate::{Error, Result},
    opentelemetry::{global, trace::TracerProvider},
    opentelemetry_otlp::WithExportConfig,
    opentelemetry_sdk::{
        Resource,
        trace::{RandomIdGenerator, Sampler},
    },
    tracing_opentelemetry::OpenTelemetrySpanExt,
};

/// The `http_request` span created by the logging layer, stored in the request
/// extensions so inner middleware can record fields on it even when another
/// layer (for example the session layer's `call` span) has entered a child span.
#[derive(Clone, Debug)]
pub(crate) struct RequestSpan(pub(crate) tracing::Span);

/// Stores the current (`http_request`) span in the request extensions.
async fn capture_request_span(
    mut request: Request<Body>,
    next: axum::middleware::Next,
) -> axum::response::Response {
    request
        .extensions_mut()
        .insert(RequestSpan(tracing::Span::current()));
    next.run(request).await
}

/// Byte-scale buckets for the built-in response-body-size histogram, used
/// whenever default histogram buckets are on (seconds would be meaningless).
#[cfg(feature = "metrics")]
const BODY_SIZE_BUCKETS: &[f64] = &[
    64.0,
    256.0,
    1024.0,
    4096.0,
    16384.0,
    65536.0,
    262_144.0,
    1_048_576.0,
    4_194_304.0,
    16_777_216.0,
];

/// Every name a built-in axum-prometheus metric can be recorded under: the
/// prefixed name once the layer has set it, the name this crate's prefix gives
/// (for recorders built before any layer, e.g. `LocalMetrics`), and the
/// unprefixed default.
#[cfg(feature = "metrics")]
fn builtin_metric_names(
    prefixed: &std::sync::OnceLock<String>,
    unprefixed: &str,
    suffix: &str,
) -> Vec<String> {
    let mut names = vec![
        format!("{}_{suffix}", env!("CARGO_PKG_NAME")),
        unprefixed.to_string(),
    ];
    if let Some(name) = prefixed.get()
        && !names.contains(name)
    {
        names.insert(0, name.clone());
    }
    names
}

/// Configures a Prometheus builder from the metrics settings.
///
/// Replicates `axum-prometheus`'s default handle for the built-in HTTP duration
/// histogram — matching on the **prefixed** metric name, because the metrics
/// layer records its own duration series under the prefixed key — then layers
/// the per-metric buckets, default buckets, global labels, and idle timeout on
/// top. The only error the bucket calls return is the empty-bucket case, which
/// is pre-guarded.
#[cfg(feature = "metrics")]
pub(crate) fn configure_metrics_recorder(
    settings: &MetricsRecorderSettings,
) -> std::result::Result<
    axum_prometheus::metrics_exporter_prometheus::PrometheusBuilder,
    axum_prometheus::metrics_exporter_prometheus::BuildError,
> {
    use axum_prometheus::metrics_exporter_prometheus::{Matcher, PrometheusBuilder};
    use metrics_util::MetricKindMask;

    // (1) The built-in duration histogram, exactly as the default handle does.
    let mut recorder = PrometheusBuilder::new();
    for name in builtin_metric_names(
        &axum_prometheus::PREFIXED_HTTP_REQUESTS_DURATION_SECONDS,
        axum_prometheus::AXUM_HTTP_REQUESTS_DURATION_SECONDS,
        "http_requests_duration_seconds",
    ) {
        recorder = recorder.set_buckets_for_metric(
            Matcher::Full(name),
            axum_prometheus::utils::SECONDS_DURATION_BUCKETS,
        )?;
    }

    // (2) Per-metric custom buckets. Empty lists are skipped.
    for cfg in &settings.buckets {
        if cfg.buckets.is_empty() {
            tracing::warn!(
                metric = %cfg.metric,
                "metrics_buckets entry has an empty bucket list; skipping"
            );
            continue;
        }
        recorder = recorder.set_buckets_for_metric(cfg.to_matcher(), &cfg.buckets)?;
    }

    // (3) Default buckets for every other histogram, so facade histograms render
    //     as histograms rather than summaries. The response-body-size histogram
    //     gets byte-scale buckets unless the user configured it.
    if let Some(default_buckets) = settings.default_buckets.as_deref()
        && !default_buckets.is_empty()
    {
        for name in builtin_metric_names(
            &axum_prometheus::PREFIXED_HTTP_RESPONSE_BODY_SIZE,
            axum_prometheus::AXUM_HTTP_RESPONSE_BODY_SIZE,
            "http_response_body_size",
        ) {
            if !settings.buckets.iter().any(|cfg| cfg.matches(&name)) {
                recorder =
                    recorder.set_buckets_for_metric(Matcher::Full(name), BODY_SIZE_BUCKETS)?;
            }
        }
        recorder = recorder.set_buckets(default_buckets)?;
    }

    // (4) Global constant labels.
    for (key, value) in &settings.global_labels {
        recorder = recorder.add_global_label(key, value);
    }

    // (5) Idle eviction across all metric kinds (opt-in).
    if let Some(timeout) = settings.idle_timeout {
        recorder = recorder.idle_timeout(MetricKindMask::ALL, Some(timeout));
    }

    Ok(recorder)
}

/// Configures the builder, falling back to a plain one on a (practically
/// unreachable) configuration error.
#[cfg(feature = "metrics")]
fn metrics_builder(
    settings: &MetricsRecorderSettings,
) -> axum_prometheus::metrics_exporter_prometheus::PrometheusBuilder {
    configure_metrics_recorder(settings).unwrap_or_else(|error| {
        tracing::error!(
            %error,
            "failed to configure custom Prometheus metrics; using a plain recorder"
        );
        axum_prometheus::metrics_exporter_prometheus::PrometheusBuilder::new()
    })
}

/// Builds and installs the process-wide Prometheus recorder, returning its handle.
///
/// On a double-install it logs a warning and returns a throwaway handle so
/// `/metrics` still renders (empty) instead of panicking.
#[cfg(feature = "metrics")]
fn install_metrics_recorder(
    settings: &MetricsRecorderSettings,
) -> axum_prometheus::metrics_exporter_prometheus::PrometheusHandle {
    use axum_prometheus::metrics_exporter_prometheus::PrometheusBuilder;

    match metrics_builder(settings).install_recorder() {
        Ok(handle) => {
            let upkeep_handle = handle.clone();
            let interval = settings
                .upkeep_timeout
                .unwrap_or(std::time::Duration::from_secs(5));
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(interval).await;
                    upkeep_handle.run_upkeep();
                }
            });
            handle
        }
        Err(error) => {
            tracing::warn!(
                %error,
                "failed to install custom Prometheus recorder (a global recorder is \
                 likely already installed); /metrics will render an empty registry"
            );
            PrometheusBuilder::new().build_recorder().handle()
        }
    }
}

/// Builds a Prometheus recorder **without** installing it globally (for
/// [`crate::testing::LocalMetrics`]).
#[cfg(feature = "metrics")]
pub(crate) fn build_local_recorder(
    http: &crate::HttpConfig,
) -> axum_prometheus::metrics_exporter_prometheus::PrometheusRecorder {
    metrics_builder(&MetricsRecorderSettings::from_config(http)).build_recorder()
}

/// The recorder-affecting settings a Prometheus recorder was installed with.
///
/// Kept next to the installed handle so a later call with different settings can
/// be detected and reported (the recorder is fixed at install time).
#[cfg(feature = "metrics")]
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct MetricsRecorderSettings {
    buckets: Vec<crate::MetricBucketsConfig>,
    default_buckets: Option<Vec<f64>>,
    global_labels: std::collections::BTreeMap<String, String>,
    idle_timeout: Option<std::time::Duration>,
    upkeep_timeout: Option<std::time::Duration>,
}

#[cfg(feature = "metrics")]
impl MetricsRecorderSettings {
    fn from_config(http: &crate::HttpConfig) -> Self {
        Self {
            buckets: http.metrics_buckets.clone(),
            default_buckets: http.effective_metrics_default_buckets(),
            global_labels: http.metrics_global_labels.clone(),
            idle_timeout: http.metrics_idle_timeout,
            upkeep_timeout: http.metrics_upkeep_timeout,
        }
    }
}

/// The process-wide Prometheus recorder handle and the settings it was built with.
///
/// The `metrics` facade permits a single global recorder per process, so it is
/// installed at most once and every later request for it gets a clone.
#[cfg(feature = "metrics")]
static INSTALLED_METRICS: std::sync::OnceLock<(
    axum_prometheus::metrics_exporter_prometheus::PrometheusHandle,
    MetricsRecorderSettings,
)> = std::sync::OnceLock::new();

/// Returns the `'static` metrics route, allocated at most once per process.
///
/// `with_ignore_pattern` borrows the pattern for the layer's `'static` lifetime.
/// A process-lifetime `OnceLock` avoids `Box::leak` and repeated allocation.
#[cfg(feature = "metrics")]
fn metrics_path(http: &crate::HttpConfig) -> &'static str {
    static METRICS_PATH: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    METRICS_PATH
        .get_or_init(|| http.metrics_route.clone())
        .as_str()
}

/// Builds the metrics layer and returns it with a recorder handle: `injected`
/// when given (a recorder that is not installed globally, see
/// [`FluentRouter::with_metrics_handle`]), otherwise the process-wide recorder,
/// installed on first use and reused afterwards.
#[cfg(feature = "metrics")]
fn metrics_pair(
    http: &crate::HttpConfig,
    injected: Option<axum_prometheus::metrics_exporter_prometheus::PrometheusHandle>,
) -> (
    axum_prometheus::PrometheusMetricLayer<'static>,
    axum_prometheus::metrics_exporter_prometheus::PrometheusHandle,
) {
    const PACKAGE_NAME: &str = env!("CARGO_PKG_NAME");

    // axum-prometheus panics if the metric-name prefix is set twice, so it is
    // applied by the first caller only. The lock makes that check-and-set (and the
    // install below) atomic across threads; a poisoned lock is still usable.
    static BUILD_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    static PREFIX_SET: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let _guard = BUILD_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    let settings = MetricsRecorderSettings::from_config(http);
    let mut builder = PrometheusMetricLayerBuilder::new()
        .enable_response_body_size(true)
        .with_ignore_pattern(metrics_path(http));
    if !PREFIX_SET.swap(true, std::sync::atomic::Ordering::SeqCst) {
        builder = builder.with_prefix(PACKAGE_NAME);
    }

    if let Some(handle) = injected {
        return builder.with_metrics_from_fn(move || handle).build_pair();
    }

    // `with_metrics_from_fn` invokes the closure SYNCHRONOUSLY, after
    // `with_prefix` has populated the prefix globals. Installing inside
    // `get_or_init` makes the install-and-store step race-free.
    builder
        .with_metrics_from_fn(|| {
            let (handle, installed) = INSTALLED_METRICS
                .get_or_init(|| (install_metrics_recorder(&settings), settings.clone()));
            if *installed != settings {
                tracing::warn!(
                    "a Prometheus recorder is already installed with different metrics settings \
                     (metrics_buckets / metrics_default_buckets / metrics_global_labels / \
                     metrics_idle_timeout / metrics_upkeep_timeout); reusing it and ignoring the \
                     new settings"
                );
            }
            handle.clone()
        })
        .build_pair()
}

#[cfg(feature = "metrics")]
impl<T> crate::Config<T>
where
    T: Clone + Default,
{
    /// Installs the Prometheus recorder and returns the metrics layer and handle.
    ///
    /// This does what [`FluentRouter::setup_metrics`] does internally, but lets you
    /// do it up front — for example to record metrics before the router exists, or
    /// to serve `/metrics` yourself. The returned pair is:
    ///
    /// - a [`PrometheusMetricLayer`](crate::PrometheusMetricLayer) to add to a router, and
    /// - a [`PrometheusHandle`](crate::PrometheusHandle) whose `render()` produces the
    ///   scrape output.
    ///
    /// The recorder is installed **once per process** and honours the
    /// `metrics_buckets`, `metrics_global_labels`, `metrics_idle_timeout` and
    /// `metrics_upkeep_timeout` settings of the first call. Later calls — including
    /// the one made by `setup_metrics()` — reuse the installed recorder. If a later
    /// call has different recorder settings, a warning is logged and the new
    /// settings are ignored.
    ///
    /// Returns `None` when `http.with_metrics` is `false` (nothing is installed).
    ///
    /// # Panics
    ///
    /// Must be called from within a Tokio runtime: the recorder spawns a periodic
    /// upkeep task.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use axum_conf::Config;
    /// # #[tokio::main] async fn main() {
    /// let mut config = Config::new();
    /// config.http.with_metrics = true;
    /// let (layer, handle) = config.install_metrics().expect("metrics enabled");
    /// metrics::counter!("startup_total").increment(1);
    /// println!("{}", handle.render());
    /// # drop(layer);
    /// # }
    /// ```
    #[must_use]
    pub fn install_metrics(
        &self,
    ) -> Option<(
        axum_prometheus::PrometheusMetricLayer<'static>,
        axum_prometheus::metrics_exporter_prometheus::PrometheusHandle,
    )> {
        self.http
            .with_metrics
            .then(|| metrics_pair(&self.http, None))
    }
}

impl<State> FluentRouter<State>
where
    State: Clone + Send + Sync + 'static,
{
    /// Sets up Prometheus metrics collection and endpoint.
    ///
    /// When `config.http.with_metrics` is true, this method:
    /// - Adds a metrics endpoint at the configured route (default: `/metrics`)
    /// - Installs Prometheus metric collection middleware
    /// - Tracks request counts, durations, and HTTP status codes
    ///
    /// Metrics are exposed in Prometheus format for scraping by monitoring systems.
    ///
    /// # Configuration
    ///
    /// ```toml
    /// [http]
    /// with_metrics = true
    /// metrics_route = "/metrics"
    /// ```
    ///
    /// # Customization
    ///
    /// The built-in HTTP duration histogram is always preserved. The `[http]`
    /// fields below shape the recorder:
    ///
    /// - `metrics_default_buckets` — default buckets for every histogram recorded
    ///   through the `metrics` facade, so it renders as a bucketed histogram
    ///   (`_bucket{le=…}`). Defaults to a latency set in seconds; `[]` renders such
    ///   histograms as summaries (the pre-0.9 behaviour).
    /// - `metrics_buckets` — per-metric bucket overrides. The `metric` name is the
    ///   **raw** recorded name (facade metrics are *not* `axum_conf_`-prefixed).
    /// - `metrics_global_labels` — constant labels added to every exported series.
    /// - `metrics_idle_timeout` — evict metrics not updated within the duration.
    /// - `metrics_upkeep_timeout` — interval of the recorder upkeep loop (default 5s).
    /// - `metrics_bind_addr` — serve `metrics_route` on its own listener (see
    ///   [`take_metrics_router`](Self::take_metrics_router)).
    ///
    /// ```toml
    /// [[http.metrics_buckets]]
    /// metric  = "widget_seconds"
    /// buckets = [0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0]
    ///
    /// [http.metrics_global_labels]
    /// service = "widget"
    /// ```
    ///
    /// # Tests
    ///
    /// The recorder is process-global. To test with metrics on, use
    /// [`LocalMetrics`](crate::testing::LocalMetrics) with
    /// [`with_metrics_handle`](Self::with_metrics_handle), which installs nothing
    /// globally.
    #[cfg(feature = "metrics")]
    #[must_use]
    pub fn setup_metrics(mut self) -> Self {
        if !(self.config.http.with_metrics && self.is_middleware_enabled(HttpMiddleware::Metrics)) {
            return self;
        }
        tracing::trace!(
            route = %self.config.http.metrics_route,
            bind_addr = ?self.config.http.metrics_bind_addr,
            "Metrics middleware enabled"
        );
        let metrics_path = metrics_path(&self.config.http);
        // An injected handle (`with_metrics_handle`) is used as is; otherwise the
        // process-wide recorder is reused if already installed (e.g. by
        // `Config::install_metrics`) or installed now.
        let injected = self.metrics.handle.take();
        let (prometheus_layer, metrics_handle) = metrics_pair(&self.config.http, injected);
        // `setup_oidc` runs before this step, so describe here, once the recorder
        // is in place. Only the code flow refreshes tokens.
        #[cfg(feature = "keycloak")]
        if self
            .config
            .http
            .oidc
            .as_ref()
            .is_some_and(|o| o.redirect_uri.is_some())
        {
            super::oidc_flow::describe_refresh_metrics();
        }
        let render = move || {
            let handle = metrics_handle.clone();
            async move { handle.render() }
        };

        // The scrape endpoint: plain, or behind its own Basic Auth credential.
        fn secure<S: Clone + Send + Sync + 'static>(
            router: axum::Router<S>,
            _config: &crate::HttpConfig,
        ) -> axum::Router<S> {
            #[cfg(feature = "basic-auth")]
            if let Some(basic_auth) = &_config.metrics_basic_auth {
                return super::auth::with_basic_auth(router, basic_auth);
            }
            router
        }

        if self.config.http.metrics_bind_addr.is_some() {
            // Served by its own listener (see `start` / `take_metrics_router`); the
            // main port answers 404 for the route.
            let router = axum::Router::new().route(metrics_path, axum::routing::get(render));
            self.metrics.router = Some(secure(router, &self.config.http));
        } else {
            let router = axum::Router::new().route(metrics_path, axum::routing::get(render));
            self.inner = self.inner.merge(secure(router, &self.config.http));
        }

        self.inner = self.inner.layer(prometheus_layer);
        self
    }

    /// Uses `handle` for the `/metrics` endpoint and the metrics layer instead of
    /// the process-wide recorder, so nothing is installed globally. Pair it with
    /// [`LocalMetrics`](crate::testing::LocalMetrics) in tests.
    #[cfg(feature = "metrics")]
    #[must_use]
    pub fn with_metrics_handle(
        mut self,
        handle: axum_prometheus::metrics_exporter_prometheus::PrometheusHandle,
    ) -> Self {
        self.metrics.handle = Some(handle);
        self
    }

    /// Takes the router serving `metrics_route` when `[http] metrics_bind_addr`
    /// is set, for applications that serve the main router themselves (via
    /// [`into_inner`](Self::into_inner)) and must bind the metrics listener too.
    /// [`start`](Self::start) serves it automatically. `None` when metrics are
    /// served on the main port, disabled, or already taken.
    #[cfg(feature = "metrics")]
    pub fn take_metrics_router(&mut self) -> Option<axum::Router> {
        self.metrics.router.take()
    }

    /// No-op when `metrics` feature is disabled.
    #[cfg(not(feature = "metrics"))]
    #[must_use]
    pub fn setup_metrics(self) -> Self {
        if self.config.http.with_metrics {
            tracing::warn!(
                "Metrics are enabled in config but the 'metrics' feature is not enabled. \
                 Add `metrics` to your Cargo.toml features to enable metrics support."
            );
        }
        self
    }

    /// Sets up HTTP request/response logging middleware.
    ///
    /// Adds structured tracing for all HTTP requests, logging:
    /// - Request method and path
    /// - Response status code
    /// - Request duration
    /// - Client IP address
    /// - Request ID (when available)
    ///
    /// Log output format is controlled by the `logging.format` configuration.
    /// Request IDs are automatically included in the trace span context.
    ///
    /// When OpenTelemetry is enabled, extracts trace context from incoming W3C traceparent headers
    /// and propagates it through the application for distributed tracing.
    #[must_use]
    pub fn setup_logging(mut self) -> Self {
        if !self.is_middleware_enabled(HttpMiddleware::Logging) {
            tracing::trace!("Logging middleware skipped (disabled in config)");
            return self;
        }

        let log_query = self.config.logging.log_query;
        if log_query == LogQuery::Full && self.config.is_production {
            tracing::warn!(
                "logging.log_query = \"full\" in production: request query strings (OIDC \
                 authorization codes, Datastar signals, ...) will be written to the logs"
            );
        }

        tracing::trace!(?log_query, "Logging middleware enabled");
        self.inner = self
            .inner
            // Inner to the trace layer, so it captures the `http_request` span.
            .layer(axum::middleware::from_fn(capture_request_span))
            .layer(
                TowerHTTPLayer::new_for_http().make_span_with(move |request: &Request<Body>| {
                    let request_id = request
                        .headers()
                        .get("x-request-id")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("unknown");

                    // The query string stays out of the span by default: every
                    // event emitted inside the span (including WARN lines from
                    // handlers) inherits these fields, and the query carries
                    // secrets such as the OIDC callback's authorization `code`.
                    let span = match log_query {
                        LogQuery::Full => tracing::info_span!(
                            "http_request",
                            method = %request.method(),
                            uri = %request.uri(),
                            request_id = %request_id,
                            client_ip = tracing::field::Empty,
                            user = tracing::field::Empty,
                        ),
                        LogQuery::Keys => tracing::info_span!(
                            "http_request",
                            method = %request.method(),
                            uri = %request.uri().path(),
                            query_keys = %request.uri().query().map(LogQuery::query_keys).unwrap_or_default(),
                            request_id = %request_id,
                            client_ip = tracing::field::Empty,
                            user = tracing::field::Empty,
                        ),
                        LogQuery::None => tracing::info_span!(
                            "http_request",
                            method = %request.method(),
                            uri = %request.uri().path(),
                            request_id = %request_id,
                            client_ip = tracing::field::Empty,
                            user = tracing::field::Empty,
                        ),
                    };

                    if let Some(super::client_ip::ClientIp(ip)) =
                        request.extensions().get::<super::client_ip::ClientIp>()
                    {
                        span.record("client_ip", tracing::field::display(ip));
                    }

                    // Extract OpenTelemetry context from incoming headers if feature is enabled
                    #[cfg(feature = "opentelemetry")]
                    {
                        use opentelemetry::propagation::Extractor;

                        // Create an extractor that reads from HTTP headers
                        struct HeaderExtractor<'a>(&'a http::HeaderMap);

                        impl<'a> Extractor for HeaderExtractor<'a> {
                            fn get(&self, key: &str) -> Option<&str> {
                                self.0.get(key).and_then(|v| v.to_str().ok())
                            }

                            fn keys(&self) -> Vec<&str> {
                                self.0.keys().map(|k| k.as_str()).collect()
                            }
                        }

                        let extractor = HeaderExtractor(request.headers());
                        let context =
                            opentelemetry::global::get_text_map_propagator(|propagator| {
                                propagator.extract(&extractor)
                            });

                        // Set the extracted context as the parent of this span.
                        if let Err(e) = span.set_parent(context) {
                            tracing::debug!(
                                error = %e,
                                "Failed to attach extracted OpenTelemetry context to span"
                            );
                        }
                    }

                    span
                }),
            );

        self
    }

    /// Initializes OpenTelemetry distributed tracing with W3C Trace Context propagation.
    ///
    /// Sets up OTLP export to a collector (e.g., Jaeger, Tempo) for distributed tracing and
    /// configures automatic extraction and injection of W3C `traceparent` and `tracestate` headers.
    /// This enables seamless trace propagation across microservices.
    ///
    /// This must be called before other setup methods to ensure traces are properly captured.
    ///
    /// # Configuration
    ///
    /// ```toml
    /// [logging.opentelemetry]
    /// endpoint = "http://localhost:4317"
    /// service_name = "my-service"
    /// ```
    ///
    /// # Returns
    ///
    /// A `Result` containing the configured router or an error if initialization fails.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Cannot connect to the OTLP endpoint
    /// - Configuration is invalid
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # use axum_conf::{Config, FluentRouter};
    /// # async fn example() -> axum_conf::Result<()> {
    /// let config: Config = Config::default();
    /// let router = FluentRouter::without_state(config)?
    ///     .setup_opentelemetry()?
    ///     .setup_logging()
    ///     .into_inner();
    /// # Ok(())
    /// # }
    /// ```
    #[cfg(feature = "opentelemetry")]
    pub fn setup_opentelemetry(mut self) -> Result<Self> {
        if let Some(otel_config) = &self.config.logging.opentelemetry {
            use tracing_subscriber::prelude::*;

            let service_name = otel_config
                .service_name
                .clone()
                .unwrap_or_else(|| env!("CARGO_PKG_NAME").to_string());

            // Create OTLP exporter using new() with endpoint
            let exporter = opentelemetry_otlp::SpanExporter::builder()
                .with_tonic()
                .with_endpoint(&otel_config.endpoint)
                .build()
                .map_err(|e| Error::internal(format!("Failed to create OTLP exporter: {}", e)))?;

            // Create tracer provider
            let provider = opentelemetry_sdk::trace::SdkTracerProvider::builder()
                .with_batch_exporter(exporter)
                .with_id_generator(RandomIdGenerator::default())
                .with_sampler(Sampler::AlwaysOn)
                .with_resource(
                    Resource::builder()
                        .with_service_name(service_name.clone())
                        .build(),
                )
                .build();

            // Set as global tracer provider
            global::set_tracer_provider(provider.clone());

            // Set up W3C trace context propagation (traceparent/tracestate headers)
            global::set_text_map_propagator(
                opentelemetry_sdk::propagation::TraceContextPropagator::new(),
            );

            // Create OpenTelemetry tracing layer to bridge tracing spans to OpenTelemetry
            let tracer = provider.tracer(service_name);
            let otel_layer = tracing_opentelemetry::layer().with_tracer(tracer);

            // Compose the OTel layer with the fmt + env-filter subscriber and
            // initialize ONCE. Previously this built a separate, disconnected
            // registry whose `try_init` silently lost to any prior init (so spans
            // never exported). `setup_tracing_with` owns the single global
            // subscriber, so callers must NOT also call `Config::setup_tracing()`
            // when OpenTelemetry is enabled — this method initializes logging too.
            let endpoint = otel_config.endpoint.clone();
            self.config
                .setup_tracing_with(|subscriber| subscriber.with(otel_layer));

            // Retain the provider so its batch exporter can be flushed on shutdown.
            self.otel_provider = Some(provider);

            tracing::info!(
                endpoint = %endpoint,
                "OpenTelemetry tracing initialized with context propagation"
            );
        }
        Ok(self)
    }
}
