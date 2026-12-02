//! Core FluentRouter struct and initialization methods.

use tokio_util::sync::CancellationToken;
#[cfg(any(
    feature = "rate-limiting",
    feature = "deduplication",
    feature = "session"
))]
use tokio_util::task::AbortOnDropHandle;

use {
    super::shutdown::ShutdownNotifier,
    crate::{Config, HttpMiddleware, Result, StaticDirRoute},
    axum::Router,
    serde::de::DeserializeOwned,
    tokio::sync::broadcast,
    tower_http::{services::fs::ServeDir, set_header::SetResponseHeaderLayer},
};

/// Guards for the router's background maintenance tasks.
///
/// Each [`AbortOnDropHandle`] keeps its periodic task running for as long as the
/// router lives and aborts it when the router is dropped. Grouping the handles
/// here keeps the per-task `#[cfg]` gating in one place instead of scattered
/// across [`FluentRouter`]'s field list.
#[cfg(any(
    feature = "rate-limiting",
    feature = "deduplication",
    feature = "session"
))]
#[derive(Default)]
pub(crate) struct TaskGuards {
    /// Rate-limiter (`tower_governor`) stale-entry cleanup task.
    #[cfg(feature = "rate-limiting")]
    pub(crate) governor: Option<AbortOnDropHandle<()>>,
    /// Request-deduplication expired-entry cleanup task.
    #[cfg(feature = "deduplication")]
    pub(crate) dedup_cleanup: Option<AbortOnDropHandle<()>>,
    /// Session-store expired-record sweep task (in-memory or Postgres store).
    #[cfg(feature = "session")]
    pub(crate) session_cleanup: Option<AbortOnDropHandle<()>>,
}

/// Fluent builder for axum::Router with configuration-based middleware setup.
///
/// This wrapper around `axum::Router` provides a fluent API for configuring middleware
/// and routes based on the application configuration. Create instances using
/// [`FluentRouter::without_state`] or [`FluentRouter::with_state`].
///
/// The router forwards layering and nesting calls to the underlying `axum::Router`,
/// allowing middleware to be set up at any stage through dedicated `setup_*` methods.
///
/// If the configuration has a static files directory configured as a fallback,
/// it will be automatically set up. For all other directories, call
/// [`FluentRouter::setup_directories`] to install the necessary middleware.
///
/// # Graceful Shutdown
///
/// `FluentRouter` provides built-in support for graceful shutdown notifications.
/// Components can subscribe to shutdown events or use a cancellation token:
///
/// ```rust,no_run
/// use axum_conf::{Config, FluentRouter, ShutdownPhase};
///
/// # async fn example() -> axum_conf::Result<()> {
/// let router = FluentRouter::without_state(Config::<()>::default())?;
///
/// // Option 1: Simple cancellation token for background tasks
/// let token = router.cancellation_token();
/// tokio::spawn(async move {
///     loop {
///         tokio::select! {
///             _ = token.cancelled() => break,
///             _ = do_work() => {}
///         }
///     }
/// });
///
/// // Option 2: Subscribe to shutdown phases for complex cleanup
/// let mut rx = router.shutdown_notifier().subscribe();
/// tokio::spawn(async move {
///     while let Ok(phase) = rx.recv().await {
///         match phase {
///             ShutdownPhase::Initiated => println!("Shutting down..."),
///             _ => {}
///         }
///     }
/// });
/// # async fn do_work() {}
/// # Ok(())
/// # }
/// ```
pub struct FluentRouter<State = ()> {
    pub(crate) config: Config,
    pub(crate) state: State,
    pub(crate) inner: Router<State>,
    /// Guards for background maintenance tasks; each handle aborts its task when
    /// the router is dropped.
    #[cfg(any(
        feature = "rate-limiting",
        feature = "deduplication",
        feature = "session"
    ))]
    pub(crate) task_guards: TaskGuards,
    pub(crate) panic_channel: Option<tokio::sync::mpsc::Sender<String>>,
    pub(crate) shutdown_notifier: ShutdownNotifier,
    /// Optional application-supplied readiness check, composed with the built-in
    /// database/circuit-breaker checks in [`Self::setup_readiness`].
    pub(crate) readiness_check: Option<super::readiness::ReadinessCheck<State>>,
    /// Builder override for `http.readiness_check_database`; `None` defers to config.
    pub(crate) readiness_check_database: Option<bool>,
    #[cfg(feature = "postgres")]
    pub(crate) db_pool: sqlx_postgres::PgPool,
    #[cfg(feature = "circuit-breaker")]
    pub(crate) circuit_breaker_registry: crate::circuit_breaker::CircuitBreakerRegistry,
    /// Retained OpenTelemetry tracer provider, flushed during graceful shutdown.
    #[cfg(feature = "opentelemetry")]
    pub(crate) otel_provider: Option<opentelemetry_sdk::trace::SdkTracerProvider>,
    /// Application layers registered with `with_middleware_at`.
    pub(crate) hooks: super::hooks::Hooks<State>,
    /// The session store or layer registered in place of the configured one.
    #[cfg(feature = "session")]
    pub(crate) session: super::session_layer::SessionSetup<State>,
    /// Injected recorder handle and the separate metrics listener's router.
    #[cfg(feature = "metrics")]
    pub(crate) metrics: MetricsParts,
}

/// Metrics state carried by [`FluentRouter`].
#[cfg(feature = "metrics")]
#[derive(Default)]
pub(crate) struct MetricsParts {
    /// A handle injected with `with_metrics_handle` (not installed globally).
    pub(crate) handle: Option<axum_prometheus::metrics_exporter_prometheus::PrometheusHandle>,
    /// The router for `metrics_bind_addr`, served by `start`.
    pub(crate) router: Option<Router>,
}

impl FluentRouter {
    /// Creates a new `FluentRouter` without application state.
    ///
    /// Accepts any `Config<T>` and extracts the base configuration fields,
    /// discarding the application-specific config. To preserve your app config,
    /// clone `config.app` before calling this method.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// use axum_conf::{Config, FluentRouter};
    /// use serde::Deserialize;
    ///
    /// #[derive(Debug, Clone, Default, Deserialize)]
    /// struct MyAppConfig {
    ///     #[serde(default)]
    ///     api_key: String,
    /// }
    ///
    /// # fn example() -> axum_conf::Result<()> {
    /// let config: Config<MyAppConfig> = Config::default();
    /// let my_settings = config.app.clone();  // Preserve app config
    /// let router = FluentRouter::without_state(config)?;
    /// // Use my_settings in your handlers via state
    /// # Ok(())
    /// # }
    /// ```
    pub fn without_state<T>(config: Config<T>) -> Result<FluentRouter<()>>
    where
        T: DeserializeOwned + Clone + Default,
    {
        // Extract base config, discarding app-specific fields
        let base_config: Config<()> = Config {
            http: config.http,
            #[cfg(feature = "postgres")]
            database: config.database,
            logging: config.logging,
            #[cfg(feature = "circuit-breaker")]
            circuit_breaker: config.circuit_breaker,
            app: (),
            is_production: config.is_production,
        };
        FluentRouter::<()>::with_state(base_config, ())
    }
}

impl<State> FluentRouter<State>
where
    State: Clone + Send + Sync + 'static,
{
    /// Creates a new `FluentRouter` with the provided configuration.
    ///
    /// Validates the configuration. Static file directories — including any
    /// fallback directory — are wired by [`Self::setup_middleware`]; call it (or
    /// `setup_fallback_files`/`setup_directories` explicitly) after construction.
    /// If a configuration for a database pool is provided, the pool will be created
    /// and made available for health checks. It can also be accessed via a call to
    /// `db_pool()`.
    ///
    /// Accepts any `Config<T>` and extracts the base configuration fields,
    /// discarding the application-specific config. To preserve your app config,
    /// clone `config.app` before calling this method.
    ///
    /// # Arguments
    ///
    /// * `config` - The service configuration (with any app-specific type)
    /// * `state` - The application state to be shared across handlers
    ///
    /// # Returns
    ///
    /// A `Result` containing the new `FluentRouter` or an error if configuration is invalid.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Configuration validation fails
    /// - Fallback directories are marked as protected
    /// - Required configuration values are missing
    pub fn with_state<S, T>(config: Config<T>, state: S) -> Result<FluentRouter<S>>
    where
        S: Clone + Send + Sync + 'static,
        T: DeserializeOwned + Clone + Default,
    {
        // Validate the configuration
        config.validate()?;

        #[cfg(feature = "postgres")]
        let db_pool = config.create_pgpool()?;

        #[cfg(feature = "circuit-breaker")]
        let circuit_breaker_registry =
            crate::circuit_breaker::CircuitBreakerRegistry::new(&config.circuit_breaker);

        // Extract base config, discarding app-specific fields
        let base_config = Config {
            http: config.http,
            #[cfg(feature = "postgres")]
            database: config.database,
            logging: config.logging,
            #[cfg(feature = "circuit-breaker")]
            circuit_breaker: config.circuit_breaker,
            app: (),
            is_production: config.is_production,
        };

        // Create the base router and add public fallback files if configured
        let me = FluentRouter {
            config: base_config,
            state,
            inner: Router::new(),
            #[cfg(any(
                feature = "rate-limiting",
                feature = "deduplication",
                feature = "session"
            ))]
            task_guards: TaskGuards::default(),
            panic_channel: None,
            shutdown_notifier: ShutdownNotifier::default(),
            readiness_check: None,
            readiness_check_database: None,
            #[cfg(feature = "postgres")]
            db_pool,
            #[cfg(feature = "circuit-breaker")]
            circuit_breaker_registry,
            #[cfg(feature = "opentelemetry")]
            otel_provider: None,
            hooks: super::hooks::Hooks::default(),
            #[cfg(feature = "session")]
            session: super::session_layer::SessionSetup::default(),
            #[cfg(feature = "metrics")]
            metrics: MetricsParts::default(),
        };

        // Note: fallback static files are wired by `setup_middleware`, which must
        // be the sole caller of `setup_fallback_files` (it documents "must be
        // last"). Calling it here too would set `Router::fallback_service` twice
        // and panic when a fallback directory is configured.
        Ok(me)
    }

    /// Returns a reference to the shutdown notifier.
    ///
    /// Use this to subscribe to shutdown phase notifications for coordinated
    /// cleanup across multiple components.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// use axum_conf::{Config, FluentRouter, ShutdownPhase};
    ///
    /// # async fn example() -> axum_conf::Result<()> {
    /// let router = FluentRouter::without_state(Config::<()>::default())?;
    /// let notifier = router.shutdown_notifier();
    ///
    /// // Subscribe from multiple places
    /// let mut rx1 = notifier.subscribe();
    /// let mut rx2 = notifier.subscribe();
    ///
    /// // Each subscriber receives all phases
    /// tokio::spawn(async move {
    ///     while let Ok(phase) = rx1.recv().await {
    ///         match phase {
    ///             ShutdownPhase::Initiated => {
    ///                 // Close external connections
    ///             }
    ///             ShutdownPhase::GracePeriodStarted { timeout } => {
    ///                 // Log remaining time
    ///             }
    ///             ShutdownPhase::GracePeriodEnded => {
    ///                 // Flush buffers
    ///             }
    ///         }
    ///     }
    /// });
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn shutdown_notifier(&self) -> &ShutdownNotifier {
        &self.shutdown_notifier
    }

    /// Returns a cancellation token that is triggered when shutdown begins.
    ///
    /// This is a convenience method equivalent to calling
    /// `router.shutdown_notifier().cancellation_token()`.
    ///
    /// The token is triggered when the server receives a shutdown signal (SIGTERM/SIGINT).
    /// Use it in background tasks to gracefully stop work.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// use axum_conf::{Config, FluentRouter};
    /// use std::time::Duration;
    ///
    /// # async fn example() -> axum_conf::Result<()> {
    /// let router = FluentRouter::without_state(Config::<()>::default())?;
    /// let token = router.cancellation_token();
    ///
    /// // Background task that respects shutdown
    /// tokio::spawn(async move {
    ///     let mut interval = tokio::time::interval(Duration::from_secs(60));
    ///     loop {
    ///         tokio::select! {
    ///             _ = token.cancelled() => {
    ///                 tracing::info!("Periodic task stopping");
    ///                 break;
    ///             }
    ///             _ = interval.tick() => {
    ///                 // Do periodic work
    ///                 tracing::debug!("Running periodic task");
    ///             }
    ///         }
    ///     }
    /// });
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Multiple Tokens
    ///
    /// Each call returns a new clone of the token. All tokens share the same
    /// cancellation state - when one is cancelled, all are cancelled:
    ///
    /// ```rust,no_run
    /// # use axum_conf::{Config, FluentRouter};
    /// # fn example() -> axum_conf::Result<()> {
    /// let router = FluentRouter::without_state(Config::<()>::default())?;
    ///
    /// let token1 = router.cancellation_token();
    /// let token2 = router.cancellation_token();
    ///
    /// // Both tokens will be cancelled simultaneously on shutdown
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn cancellation_token(&self) -> CancellationToken {
        self.shutdown_notifier.cancellation_token()
    }

    /// Returns a receiver for shutdown phase notifications.
    ///
    /// This is a convenience method equivalent to calling
    /// `router.shutdown_notifier().subscribe()`.
    ///
    /// Each call creates a new independent subscriber. Subscribers created
    /// after a phase is emitted will not receive that phase.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// use axum_conf::{Config, FluentRouter, ShutdownPhase};
    ///
    /// # async fn example() -> axum_conf::Result<()> {
    /// let router = FluentRouter::without_state(Config::<()>::default())?;
    /// let mut rx = router.subscribe_to_shutdown();
    ///
    /// tokio::spawn(async move {
    ///     while let Ok(phase) = rx.recv().await {
    ///         tracing::info!("Shutdown phase: {:?}", phase);
    ///     }
    /// });
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn subscribe_to_shutdown(&self) -> broadcast::Receiver<super::shutdown::ShutdownPhase> {
        self.shutdown_notifier.subscribe()
    }

    /// Returns the configured PostgreSQL database pool.
    #[cfg(feature = "postgres")]
    pub fn db_pool(&self) -> sqlx_postgres::PgPool {
        self.db_pool.clone()
    }

    /// Returns the circuit breaker registry.
    ///
    /// Use this to access circuit breakers for external service calls.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use axum_conf::{Config, FluentRouter};
    /// # fn example(router: &FluentRouter) {
    /// let breaker = router.circuit_breakers().get_or_default("payment-api");
    /// if breaker.should_allow() {
    ///     // make external call
    /// }
    /// # }
    /// ```
    #[cfg(feature = "circuit-breaker")]
    pub fn circuit_breakers(&self) -> &crate::circuit_breaker::CircuitBreakerRegistry {
        &self.circuit_breaker_registry
    }

    /// Returns a guarded database pool with circuit breaker protection.
    ///
    /// The returned [`crate::circuit_breaker::GuardedPool`] wraps the underlying database pool and
    /// tracks failures/successes for the specified target circuit breaker.
    ///
    /// # Arguments
    ///
    /// * `target` - The circuit breaker target name (e.g., "database")
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use axum_conf::{Config, FluentRouter};
    /// # async fn example(router: &FluentRouter) {
    /// let pool = router.guarded_db_pool("database");
    /// // Use pool.fetch_one(), pool.execute(), etc.
    /// # }
    /// ```
    #[cfg(all(feature = "circuit-breaker", feature = "postgres"))]
    pub fn guarded_db_pool(&self, target: &str) -> crate::circuit_breaker::GuardedPool {
        crate::circuit_breaker::GuardedPool::new(
            self.db_pool.clone(),
            self.circuit_breaker_registry.clone(),
            target,
        )
    }

    /// Helper method to check if a middleware is enabled in the configuration.
    /// Returns true if no middleware config is specified (all enabled by default),
    /// or if the middleware is explicitly enabled/not excluded.
    pub(crate) fn is_middleware_enabled(&self, middleware: HttpMiddleware) -> bool {
        self.config
            .http
            .middleware
            .as_ref()
            .map(|config| config.is_enabled(middleware))
            .unwrap_or(true) // If no middleware config, all are enabled
    }

    /// Sets a notification channel for panic messages.
    ///
    /// When configured, any panics caught by the panic handler middleware will
    /// send a message to this channel. Useful for monitoring, alerting, or logging
    /// panic events in production.
    ///
    /// # Arguments
    ///
    /// * `ch` - A tokio mpsc sender for panic notification messages
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # use axum_conf::{Config, FluentRouter};
    /// # async fn example() -> axum_conf::Result<()> {
    /// let (tx, mut rx) = tokio::sync::mpsc::channel(100);
    /// let config: Config = Config::default();
    ///
    /// let router = FluentRouter::without_state(config)?
    ///     .with_panic_notification_channel(tx);
    ///
    /// // In another task, receive panic notifications
    /// tokio::spawn(async move {
    ///     while let Some(panic_msg) = rx.recv().await {
    ///         eprintln!("Panic caught: {}", panic_msg);
    ///     }
    /// });
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn with_panic_notification_channel(self, ch: tokio::sync::mpsc::Sender<String>) -> Self {
        Self {
            panic_channel: Some(ch),
            ..self
        }
    }

    /// Registers an application-supplied readiness check for the `/ready` endpoint.
    ///
    /// By default the readiness probe reflects only infrastructure health
    /// (database connectivity, and the database circuit breaker when the
    /// `circuit-breaker` feature is enabled). This hook lets a service make
    /// `/ready` reflect *application* state as well — for example shedding load
    /// when a bounded worker pool is saturated — so a load balancer stops routing
    /// to an instance that cannot make progress.
    ///
    /// The check receives a clone of the application state and returns a
    /// [`Readiness`](crate::Readiness). It is **composed with** the built-in
    /// checks, not a replacement: the endpoint reports ready (`200 OK`) iff the
    /// application check returns [`Readiness::Ready`](crate::Readiness::Ready)
    /// *and* the built-in database / circuit-breaker check passes. A
    /// [`Readiness::NotReady`](crate::Readiness::NotReady) result produces a
    /// `503 Service Unavailable` whose body is the supplied message, and emits a
    /// `tracing::warn!`.
    ///
    /// The application check is evaluated **before** the database check, so a
    /// saturated service sheds load without incurring a database round-trip. Any
    /// "sustained"/anti-flap logic lives in the closure (which can track state in
    /// the application state `S`); the framework simply calls the predicate and
    /// maps the result.
    ///
    /// This works regardless of the `postgres` feature — the closure is the only
    /// signal when no database is configured.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use axum::routing::post;
    /// use axum_conf::{Config, FluentRouter, Readiness, Result};
    /// use std::sync::Arc;
    /// use tokio::sync::Semaphore;
    ///
    /// #[derive(Clone)]
    /// struct AppState {
    ///     permits: Arc<Semaphore>,
    /// }
    ///
    /// # async fn convert() {}
    /// #[tokio::main]
    /// async fn main() -> Result<()> {
    ///     let config: Config = Config::default();
    ///     let state = AppState { permits: Arc::new(Semaphore::new(8)) };
    ///
    ///     FluentRouter::<AppState>::with_state(config, state)?
    ///         .route("/convert", post(convert))
    ///         .with_readiness_check(|s: AppState| async move {
    ///             if s.permits.available_permits() == 0 {
    ///                 Readiness::not_ready("all conversion permits held")
    ///             } else {
    ///                 Readiness::ready()
    ///             }
    ///         })
    ///         .setup_middleware()
    ///         .await?
    ///         .start()
    ///         .await
    /// }
    /// ```
    #[must_use]
    pub fn with_readiness_check<F, Fut>(mut self, check: F) -> Self
    where
        F: Fn(State) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = super::readiness::Readiness> + Send + 'static,
    {
        self.readiness_check = Some(std::sync::Arc::new(move |state| Box::pin(check(state))));
        self
    }

    /// Chooses whether the readiness probe checks the database, overriding
    /// `http.readiness_check_database` from the configuration.
    ///
    /// Pass `false` to make `/ready` skip both the `SELECT 1` and the `"database"`
    /// circuit-breaker check, so readiness reflects only the application check
    /// from [`with_readiness_check`](Self::with_readiness_check). The circuit
    /// breaker keeps protecting real queries. Has no effect without the
    /// `postgres` feature.
    #[must_use]
    pub fn with_database_readiness(mut self, enabled: bool) -> Self {
        self.readiness_check_database = Some(enabled);
        self
    }

    /// Sets up all static directories configured in the HTTP section except the fallback one.
    /// If protected is true, only protected directories will be added.
    /// Otherwise only public directories are added.
    pub fn setup_directories(mut self, protected: bool) -> Result<Self> {
        // Add all other static directories
        for dir in &self.config.http.directories {
            if let StaticDirRoute::Route(route) = &dir.route
                && dir.protected == protected
            {
                let serve_dir = ServeDir::new(&dir.directory)
                    .append_index_html_on_directories(true)
                    .precompressed_br()
                    .precompressed_gzip();

                tracing::trace!(
                    %protected,
                    %route,
                    directory = %dir.directory,
                    "Setup static file mapping",
                );

                // Add cache headers if configured
                if let Some(max_age) = dir.cache_max_age {
                    let cache_value = format!("public, max-age={}", max_age);
                    self.inner = self.inner.nest_service(
                        route,
                        tower::ServiceBuilder::new()
                            .layer(SetResponseHeaderLayer::if_not_present(
                                http::header::CACHE_CONTROL,
                                http::HeaderValue::from_str(&cache_value)?,
                            ))
                            .service(serve_dir),
                    );
                } else {
                    self.inner = self.inner.nest_service(route, serve_dir);
                }
            }
        }
        Ok(self)
    }

    /// Sets up a fallback static file directory if configured.
    pub fn setup_fallback_files(mut self) -> Result<Self> {
        if let Some(dir) = self
            .config
            .http
            .directories
            .iter()
            .find(|dir| dir.is_fallback())
        {
            let serve_dir = ServeDir::new(&dir.directory)
                .append_index_html_on_directories(true)
                .precompressed_br()
                .precompressed_gzip();

            // Add cache headers if configured
            if let Some(max_age) = dir.cache_max_age {
                let cache_value = format!("public, max-age={}", max_age);
                tracing::trace!(%max_age, directory=%dir.directory, "Mapping fallback path");
                self.inner = self.inner.fallback_service(
                    tower::ServiceBuilder::new()
                        .layer(SetResponseHeaderLayer::if_not_present(
                            http::header::CACHE_CONTROL,
                            http::HeaderValue::from_str(&cache_value)?,
                        ))
                        .service(serve_dir),
                );
            } else {
                self.inner = self.inner.fallback_service(serve_dir);
            }
        }
        Ok(self)
    }

    /// Sets up public (unprotected) static file directories.
    ///
    /// Convenience method that calls `setup_directories(false)` to serve
    /// static files that don't require authentication.
    ///
    /// # Examples
    ///
    /// ```toml
    /// [[http.directories]]
    /// directory = "./public"
    /// route = "/static"
    /// protected = false
    /// ```
    pub fn setup_public_files(self) -> Result<Self> {
        self.setup_directories(false)
    }

    /// Sets up protected static file directories that require authentication.
    ///
    /// Convenience method that calls `setup_directories(true)` to serve
    /// static files only to authenticated users. Must be called after
    /// authentication middleware is set up.
    ///
    /// # Examples
    ///
    /// ```toml
    /// [[http.directories]]
    /// directory = "./private"
    /// route = "/downloads"
    /// protected = true
    /// ```
    pub fn setup_protected_files(self) -> Result<Self> {
        self.setup_directories(true)
    }
}
