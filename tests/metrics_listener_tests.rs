//! `[http] metrics_bind_addr`: `/metrics` served on its own listener by
//! `start()`, and not on the main port. Real TCP; its own process, so it may
//! install the global recorder.

#![cfg(feature = "metrics")]

use axum::{Router, routing::get};
use axum_conf::{Config, FluentRouter, HttpMiddleware, HttpMiddlewareConfig};
use std::time::Duration;

/// Reserves a free localhost port (released immediately; racy but adequate here).
fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

#[tokio::test]
async fn metrics_are_served_only_on_their_own_listener() {
    let main_port = free_port();
    let metrics_port = free_port();
    let mut config: Config = format!(
        r#"
[http]
bind_addr = "127.0.0.1"
bind_port = {main_port}
max_payload_size_bytes = "1KiB"
with_metrics = true
metrics_bind_addr = "127.0.0.1:{metrics_port}"
"#
    )
    .parse()
    .unwrap();
    config.http.middleware = Some(HttpMiddlewareConfig::Exclude(vec![
        HttpMiddleware::RateLimiting,
    ]));

    let router = FluentRouter::without_state(config)
        .unwrap()
        .merge(Router::new().route("/hello", get(|| async { "hi" })))
        .setup_middleware()
        .await
        .unwrap();
    let server = tokio::spawn(router.start());

    let client = reqwest::Client::new();
    let main = format!("http://127.0.0.1:{main_port}");
    let scrape = format!("http://127.0.0.1:{metrics_port}/metrics");

    // Wait for both listeners.
    let mut ready = false;
    for _ in 0..50 {
        if client.get(format!("{main}/hello")).send().await.is_ok()
            && client.get(&scrape).send().await.is_ok()
        {
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(ready, "listeners did not come up");

    let resp = client.get(format!("{main}/metrics")).send().await.unwrap();
    assert_eq!(resp.status(), 404, "main port must not serve /metrics");

    let resp = client.get(&scrape).send().await.unwrap();
    assert_eq!(resp.status(), 200);
    let body = resp.text().await.unwrap();
    assert!(body.contains("http_requests_total"), "{body}");

    server.abort();
}
