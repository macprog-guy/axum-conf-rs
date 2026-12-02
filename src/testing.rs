//! Test helpers.
//!
//! The `metrics` facade allows one global recorder per process, so tests that
//! build routers with metrics enabled used to share (and race on) it, and the
//! docs advised turning metrics off in tests. [`LocalMetrics`] instead installs a
//! Prometheus recorder as the **thread-local** default, and
//! [`FluentRouter::with_metrics_handle`](crate::FluentRouter::with_metrics_handle)
//! serves `/metrics` from it, so each test sees only its own metrics.

use crate::{HttpConfig, PrometheusHandle};

/// A Prometheus recorder installed as the current thread's default recorder
/// for as long as this value lives. Nothing is installed globally.
///
/// Thread-local recorders only see metrics recorded **on this thread**: use the
/// default current-thread `#[tokio::test]` runtime, and note that metrics
/// recorded by tasks spawned onto other threads are not captured.
///
/// ```rust
/// use axum::{body::Body, http::Request, routing::get};
/// use axum_conf::{Config, FluentRouter, testing::LocalMetrics};
/// use tower::ServiceExt;
///
/// # #[tokio::main(flavor = "current_thread")] async fn main() {
/// let mut config = Config::new();
/// config.http.with_metrics = true;
/// let metrics = LocalMetrics::new(&config.http);
///
/// let app = FluentRouter::without_state(config)
///     .unwrap()
///     .route("/hello", get(|| async { "hi" }))
///     .with_metrics_handle(metrics.handle())
///     .setup_metrics()
///     .into_inner();
/// app.oneshot(Request::builder().uri("/hello").body(Body::empty()).unwrap())
///     .await
///     .unwrap();
///
/// assert!(metrics.render().contains("http_requests_total"));
/// # }
/// ```
pub struct LocalMetrics {
    handle: PrometheusHandle,
    _guard: metrics::LocalRecorderGuard<'static>,
}

impl LocalMetrics {
    /// Builds a recorder from `http`'s metrics settings (buckets, default
    /// buckets, global labels, idle timeout) and makes it the current thread's
    /// default recorder until this value is dropped.
    ///
    /// The recorder is leaked so the guard can be `'static`; this is meant for
    /// tests, where that is a few kilobytes per test.
    #[must_use]
    pub fn new(http: &HttpConfig) -> Self {
        let recorder = crate::fluent::observability::build_local_recorder(http);
        let handle = recorder.handle();
        let recorder: &'static dyn metrics::Recorder = Box::leak(Box::new(recorder));
        Self {
            handle,
            _guard: metrics::set_default_local_recorder(recorder),
        }
    }

    /// The handle to give to
    /// [`FluentRouter::with_metrics_handle`](crate::FluentRouter::with_metrics_handle).
    #[must_use]
    pub fn handle(&self) -> PrometheusHandle {
        self.handle.clone()
    }

    /// Renders the recorded metrics in Prometheus text format.
    #[must_use]
    pub fn render(&self) -> String {
        self.handle.render()
    }
}

impl std::fmt::Debug for LocalMetrics {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalMetrics").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_recorders_are_isolated() {
        let http = HttpConfig::default();
        let a = LocalMetrics::new(&http);
        metrics::counter!("isolation_probe_total").increment(1);
        assert!(a.render().contains("isolation_probe_total 1"));
        drop(a);

        let b = LocalMetrics::new(&http);
        assert!(!b.render().contains("isolation_probe_total"));
    }

    #[test]
    fn facade_histograms_get_default_buckets() {
        let b = LocalMetrics::new(&HttpConfig::default());
        metrics::histogram!("probe_seconds").record(0.2);
        let out = b.render();
        assert!(out.contains("probe_seconds_bucket{le=\"0.25\"} 1"), "{out}");
    }

    #[test]
    fn empty_default_buckets_render_summaries() {
        let http = HttpConfig {
            metrics_default_buckets: Some(vec![]),
            ..HttpConfig::default()
        };
        let s = LocalMetrics::new(&http);
        metrics::histogram!("probe_summary_seconds").record(0.2);
        let out = s.render();
        assert!(!out.contains("probe_summary_seconds_bucket"), "{out}");
        assert!(out.contains("probe_summary_seconds{quantile="), "{out}");
    }

    #[test]
    fn per_metric_buckets_override_defaults() {
        let http = HttpConfig {
            metrics_buckets: vec![crate::MetricBucketsConfig {
                metric: "probe_custom".into(),
                r#match: crate::MetricMatch::Full,
                buckets: vec![7.0, 70.0],
            }],
            ..HttpConfig::default()
        };
        let m = LocalMetrics::new(&http);
        metrics::histogram!("probe_custom").record(5.0);
        let out = m.render();
        assert!(out.contains("probe_custom_bucket{le=\"7\"} 1"), "{out}");
        assert!(!out.contains("probe_custom_bucket{le=\"0.25\"}"), "{out}");
    }
}
