//! Tests that the `http_request` span keeps the query string out of the logs.
//!
//! The span's fields are inherited by every event emitted inside it, so a WARN
//! line written by a handler would otherwise carry the OIDC callback's
//! authorization `code` or Datastar's signals.

use crate::{Config, FluentRouter, LogQuery};
use axum::{Router, body::Body, http::Request, routing::get};
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

/// A `MakeWriter` that appends formatted log output to a shared buffer.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Captured {
    type Writer = Self;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

impl Captured {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

/// Sends `uri` through a router with only the logging layer, whose handler
/// emits a WARN inside the request span, and returns the captured log output.
async fn logs_for(uri: &str, log_query: LogQuery) -> String {
    let captured = Captured::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(captured.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .finish();
    // Current-thread runtime: the thread-local default covers the whole request.
    let _guard = tracing::subscriber::set_default(subscriber);
    // Callsite interest is cached process-wide; other tests running without a
    // subscriber can leave this test's spans disabled unless it is rebuilt.
    tracing::callsite::rebuild_interest_cache();

    let mut config = Config::new();
    config.logging.log_query = log_query;
    let app = FluentRouter::without_state(config)
        .unwrap()
        .merge(Router::new().route(
            "/auth/callback",
            get(|| async {
                tracing::warn!("callback handler warning");
                "ok"
            }),
        ))
        .setup_logging()
        .into_inner();

    let response = app
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert!(response.status().is_success());
    captured.text()
}

#[tokio::test]
async fn oidc_code_is_not_logged_by_default() {
    let logs = logs_for(
        "/auth/callback?code=SECRET123&state=STATE456",
        LogQuery::None,
    )
    .await;
    assert!(logs.contains("callback handler warning"), "logs: {logs}");
    assert!(
        logs.contains("uri=/auth/callback"),
        "path is recorded: {logs}"
    );
    assert!(
        !logs.contains("SECRET123"),
        "authorization code leaked: {logs}"
    );
    assert!(!logs.contains("STATE456"), "state leaked: {logs}");
    assert!(
        !logs.contains("query_keys"),
        "no keys field by default: {logs}"
    );
}

#[tokio::test]
async fn datastar_signals_are_not_logged_by_default() {
    let logs = logs_for(
        "/auth/callback?datastar=%7B%22token%22%3A%22SIGNALSECRET%22%7D",
        LogQuery::None,
    )
    .await;
    assert!(!logs.contains("SIGNALSECRET"), "signals leaked: {logs}");
    assert!(!logs.contains("datastar"), "query leaked: {logs}");
}

#[tokio::test]
async fn keys_mode_records_names_but_not_values() {
    let logs = logs_for(
        "/auth/callback?code=SECRET123&state=STATE456",
        LogQuery::Keys,
    )
    .await;
    assert!(logs.contains("query_keys=code,state"), "logs: {logs}");
    assert!(!logs.contains("SECRET123"), "value leaked: {logs}");
    assert!(!logs.contains("STATE456"), "value leaked: {logs}");
}

#[tokio::test]
async fn full_mode_records_the_query() {
    let logs = logs_for("/auth/callback?code=SECRET123", LogQuery::Full).await;
    assert!(
        logs.contains("uri=/auth/callback?code=SECRET123"),
        "logs: {logs}"
    );
}
