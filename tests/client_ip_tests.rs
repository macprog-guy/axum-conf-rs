//! Per-client rate limiting behind a trusted proxy, over real TCP: two clients
//! sharing one proxy get separate buckets when `[http.client_ip]` trusts it.

#![cfg(feature = "rate-limiting")]

use axum::{Router, routing::get};
use axum_conf::{ClientIp, Config, FluentRouter};
use std::time::Duration;

#[tokio::test]
async fn clients_behind_one_proxy_get_separate_rate_limit_buckets() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let mut config: Config = r#"
[http]
max_payload_size_bytes = "1KiB"
max_requests_per_sec = 2

[http.client_ip]
source = "x-forwarded-for"
trusted_proxies = ["127.0.0.0/8"]
"#
    .parse()
    .unwrap();
    config.http.with_metrics = false;

    let app = FluentRouter::without_state(config)
        .unwrap()
        .merge(Router::new().route(
            "/ip",
            get(|ClientIp(ip): ClientIp| async move { ip.to_string() }),
        ))
        .setup_middleware()
        .await
        .unwrap()
        .into_inner()
        .into_make_service_with_connect_info::<std::net::SocketAddr>();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let get = |ip: &'static str| {
        client
            .get(format!("{base}/ip"))
            .header("x-forwarded-for", ip)
            .send()
    };

    // The handler sees the forwarded client, not the proxy (127.0.0.1).
    let resp = get("1.1.1.1").await.unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.text().await.unwrap(), "1.1.1.1");

    // Exhaust client A's bucket (burst of 2).
    let mut limited = false;
    for _ in 0..5 {
        if get("1.1.1.1").await.unwrap().status() == 429 {
            limited = true;
            break;
        }
    }
    assert!(limited, "client A must hit its rate limit");

    // Client B, behind the same proxy, is unaffected.
    assert_eq!(get("2.2.2.2").await.unwrap().status(), 200);

    server.abort();
}
