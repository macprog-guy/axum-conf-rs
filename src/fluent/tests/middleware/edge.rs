//! Edge middleware in the full stack: client IP resolution and allowed hosts.

use crate::{ClientIp, Config, FluentRouter, HttpMiddleware, HttpMiddlewareConfig};
use axum::{
    body::Body,
    extract::ConnectInfo,
    http::{Request, StatusCode, header},
    routing::get,
};
use std::net::SocketAddr;
use tower::ServiceExt;

fn config(extra: &str) -> Config {
    let mut config: Config = format!(
        r#"
[http]
max_payload_size_bytes = "1KiB"
{extra}
"#
    )
    .parse()
    .unwrap();
    config.http.with_metrics = false;
    config.http.middleware = Some(HttpMiddlewareConfig::Exclude(vec![
        HttpMiddleware::RateLimiting,
    ]));
    config
}

async fn app(config: Config) -> axum::Router {
    FluentRouter::without_state(config)
        .unwrap()
        .route(
            "/ip",
            get(|ip: Option<ClientIp>| async move {
                ip.map_or_else(|| "none".to_string(), |ClientIp(ip)| ip.to_string())
            }),
        )
        .setup_middleware()
        .await
        .unwrap()
        .into_inner()
}

fn request(uri: &str, peer: Option<&str>, headers: &[(&str, &str)]) -> Request<Body> {
    let mut builder = Request::builder().uri(uri);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let mut request = builder.body(Body::empty()).unwrap();
    if let Some(peer) = peer {
        let addr: SocketAddr = peer.parse().unwrap();
        request.extensions_mut().insert(ConnectInfo(addr));
    }
    request
}

async fn body(response: axum::response::Response) -> String {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    String::from_utf8_lossy(&bytes).into_owned()
}

const PROXY_CONFIG: &str = r#"
[http.client_ip]
source = "x-forwarded-for"
trusted_proxies = ["10.0.0.0/8"]
max_hops = 2
"#;

#[tokio::test]
async fn client_ip_is_resolved_through_trusted_proxies() {
    let app = app(config(PROXY_CONFIG)).await;
    let response = app
        .clone()
        .oneshot(request(
            "/ip",
            Some("10.0.0.5:4000"),
            &[("x-forwarded-for", "6.6.6.6, 1.2.3.4")],
        ))
        .await
        .unwrap();
    assert_eq!(body(response).await, "1.2.3.4");

    // An untrusted peer's header is ignored.
    let response = app
        .oneshot(request(
            "/ip",
            Some("8.8.8.8:4000"),
            &[("x-forwarded-for", "1.2.3.4")],
        ))
        .await
        .unwrap();
    assert_eq!(body(response).await, "8.8.8.8");
}

#[tokio::test]
async fn client_ip_defaults_to_the_peer() {
    let app = app(config("")).await;
    let response = app
        .clone()
        .oneshot(request(
            "/ip",
            Some("10.0.0.5:4000"),
            &[("x-forwarded-for", "1.2.3.4")],
        ))
        .await
        .unwrap();
    assert_eq!(body(response).await, "10.0.0.5");
    // No ConnectInfo at all: Option<ClientIp> is None.
    let response = app.oneshot(request("/ip", None, &[])).await.unwrap();
    assert_eq!(body(response).await, "none");
}

const HOSTS_CONFIG: &str = r#"
readiness_check_database = false
allowed_hosts = ["app.example.com", "*.example.org"]
allowed_hosts_exempt_paths = ["/public-health"]
[http.client_ip]
trusted_proxies = ["10.0.0.0/8"]
"#;

#[tokio::test]
async fn allowed_hosts_accept_and_reject() {
    let app = app(config(HOSTS_CONFIG)).await;
    for (host, expected) in [
        ("app.example.com", StatusCode::OK),
        ("APP.example.com:8443", StatusCode::OK),
        ("a.example.org", StatusCode::OK),
        ("example.org", StatusCode::BAD_REQUEST),
        ("evil.com", StatusCode::BAD_REQUEST),
    ] {
        let response = app
            .clone()
            .oneshot(request("/ip", None, &[(header::HOST.as_str(), host)]))
            .await
            .unwrap();
        assert_eq!(response.status(), expected, "{host}");
    }
    // No Host header at all.
    let response = app.oneshot(request("/ip", None, &[])).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn absolute_uri_authority_is_checked() {
    let app = app(config(HOSTS_CONFIG)).await;
    let response = app
        .clone()
        .oneshot(request(
            "http://evil.com/ip",
            None,
            &[("host", "app.example.com")],
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn probes_are_exempt_from_allowed_hosts() {
    let config = config(HOSTS_CONFIG);
    let (live, ready) = (
        config.http.liveness_route.clone(),
        config.http.readiness_route.clone(),
    );
    let app = app(config).await;
    for path in [live.as_str(), ready.as_str(), "/public-health"] {
        let response = app
            .clone()
            .oneshot(request(path, None, &[("host", "10.1.2.3:3000")]))
            .await
            .unwrap();
        assert_ne!(response.status(), StatusCode::BAD_REQUEST, "{path}");
    }
}

#[tokio::test]
async fn x_forwarded_host_needs_a_trusted_peer() {
    let app = app(config(HOSTS_CONFIG)).await;
    let headers = [
        ("host", "10.1.2.3"),
        ("x-forwarded-host", "app.example.com"),
    ];
    let response = app
        .clone()
        .oneshot(request("/ip", Some("10.0.0.5:1"), &headers))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK, "trusted proxy");
    let response = app
        .oneshot(request("/ip", Some("8.8.8.8:1"), &headers))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "untrusted peer");
}

#[test]
fn edge_config_parsing_and_validation() {
    let c = config("");
    assert_eq!(
        c.http.shutdown_stream_cutoff,
        Some(std::time::Duration::ZERO)
    );
    assert!(c.http.allowed_hosts.is_empty());

    let c = config("shutdown_stream_cutoff = \"off\"");
    assert_eq!(c.http.shutdown_stream_cutoff, None);
    let c = config("shutdown_stream_cutoff = \"5s\"");
    assert_eq!(
        c.http.shutdown_stream_cutoff,
        Some(std::time::Duration::from_secs(5))
    );

    let mut c = config("allowed_hosts = [\"bad host\"]");
    assert!(c.http.validate().is_err());
    c.http.allowed_hosts = vec!["ok.example.com".into()];
    assert!(c.http.validate().is_ok());

    // A header source without trusted proxies would never be used.
    let c = config("[http.client_ip]\nsource = \"forwarded\"");
    assert!(c.http.validate().is_err());
}

/// The full stack ends an SSE response once the router's shutdown notifier
/// signals shutdown (default cutoff `0s`).
#[tokio::test(start_paused = true)]
async fn sse_stream_ends_when_shutdown_is_initiated() {
    use std::{
        convert::Infallible,
        pin::Pin,
        task::{Context, Poll},
        time::Duration,
    };

    struct Endless(tokio::time::Interval);
    impl axum::body::HttpBody for Endless {
        type Data = axum::body::Bytes;
        type Error = Infallible;
        fn poll_frame(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<Option<Result<http_body::Frame<Self::Data>, Infallible>>> {
            self.0.poll_tick(cx).map(|_| {
                Some(Ok(http_body::Frame::data(axum::body::Bytes::from_static(
                    b"data: x\n\n",
                ))))
            })
        }
    }

    let router = FluentRouter::without_state(config(""))
        .unwrap()
        .route(
            "/sse",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    Body::new(Endless(tokio::time::interval(Duration::from_millis(50)))),
                )
            }),
        )
        .setup_middleware()
        .await
        .unwrap();
    let notifier = router.shutdown_notifier().clone();
    let app = router.into_inner();

    let response = app.oneshot(request("/sse", None, &[])).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let reader = tokio::spawn(axum::body::to_bytes(response.into_body(), usize::MAX));
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(!reader.is_finished());

    notifier.emit(crate::ShutdownPhase::Initiated);
    tokio::time::timeout(Duration::from_secs(1), reader)
        .await
        .expect("the stream must end after shutdown begins")
        .unwrap()
        .unwrap();
}
