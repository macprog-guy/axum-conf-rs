//! Anonymous-session behaviour of the OIDC login flow, against an in-process
//! stub IdP (no Docker): the browser redirect creates no session, and the
//! login route's flow-state session gets the short anonymous TTL.
#![cfg(feature = "keycloak")]

use axum::{
    Json, Router,
    body::Body,
    http::{Request, StatusCode, header},
    routing::get,
};
use axum_conf::{Config, FluentRouter, HttpMiddleware, HttpMiddlewareConfig};
use tower::ServiceExt;

/// Serves a discovery document and an empty JWKS. Returns the issuer URL.
async fn spawn_stub_idp() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let doc = serde_json::json!({
        "issuer": base,
        "authorization_endpoint": format!("{base}/authorize"),
        "token_endpoint": format!("{base}/token"),
        "jwks_uri": format!("{base}/jwks"),
        "response_types_supported": ["code"],
        "subject_types_supported": ["public"],
        "id_token_signing_alg_values_supported": ["RS256"],
    });
    let app = Router::new()
        .route(
            "/jwks",
            get(|| async { Json(serde_json::json!({"keys": []})) }),
        )
        .route(
            "/.well-known/openid-configuration",
            get(move || async move { Json(doc) }),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

async fn app(issuer: &str) -> Router {
    app_with(issuer, |router| router).await
}

/// Like [`app`], with `customize` applied to the router before `setup_middleware()`.
async fn app_with(issuer: &str, customize: impl FnOnce(FluentRouter) -> FluentRouter) -> Router {
    let toml_str = format!(
        r#"
[http]
bind_addr = "127.0.0.1"
max_payload_size_bytes = "1KiB"
session_ttl = "1h"
session_anonymous_ttl = "2m"

[http.oidc]
issuer_url = "{issuer}"
realm = ""
audiences = ["test-client"]
client_id = "test-client"
client_secret = "test-secret"
redirect_uri = "http://127.0.0.1:3000/auth/callback"
auto_redirect_to_login = true
"#
    );
    let mut config: Config = toml_str.parse().expect("test config");
    config.http.with_metrics = false;
    config.http.middleware = Some(HttpMiddlewareConfig::Exclude(vec![
        HttpMiddleware::RateLimiting,
    ]));
    let router = FluentRouter::without_state(config).unwrap().merge(
        Router::new()
            .route("/dashboard", get(|| async { "dashboard" }))
            .route("/app.js", get(|| async { "js" })),
    );
    customize(router)
        .setup_middleware()
        .await
        .expect("router")
        .into_inner()
}

fn browser_get(uri: &str) -> Request<Body> {
    Request::builder()
        .uri(uri)
        .header(header::ACCEPT, "text/html,application/xhtml+xml")
        .body(Body::empty())
        .unwrap()
}

#[tokio::test]
async fn redirect_carries_return_to_and_creates_no_session() {
    let app = app(&spawn_stub_idp().await).await;
    let response = app.oneshot(browser_get("/dashboard?tab=1")).await.unwrap();
    assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(
        response.headers()[header::LOCATION],
        "/auth/login?return_to=%2Fdashboard%3Ftab%3D1"
    );
    assert!(
        response.headers().get(header::SET_COOKIE).is_none(),
        "the redirect must not create a session"
    );
}

#[tokio::test]
async fn assets_are_not_redirected() {
    let app = app(&spawn_stub_idp().await).await;
    let response = app.oneshot(browser_get("/app.js")).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.headers().get(header::SET_COOKIE).is_none());
}

#[tokio::test]
async fn login_session_gets_the_anonymous_ttl() {
    let issuer = spawn_stub_idp().await;
    let app = app(&issuer).await;
    let response = app
        .oneshot(browser_get("/auth/login?return_to=%2Fdashboard"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
    let location = response.headers()[header::LOCATION].to_str().unwrap();
    assert!(
        location.starts_with(&format!("{issuer}/authorize")),
        "{location}"
    );

    let cookie = response.headers()[header::SET_COOKIE].to_str().unwrap();
    assert!(
        cookie.contains("Max-Age=120"),
        "flow-state session must use session_anonymous_ttl: {cookie}"
    );
}

#[tokio::test]
async fn unsafe_return_to_is_ignored() {
    // An open-redirect attempt is accepted by the route but never stored; the
    // login still proceeds.
    let app = app(&spawn_stub_idp().await).await;
    let response = app
        .oneshot(browser_get("/auth/login?return_to=%2F%2Fevil.example"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
}

/// The login flow keeps working with an application-supplied session layer: the
/// flow state lands in that layer's cookie, still with the anonymous TTL.
#[tokio::test]
async fn login_works_with_a_custom_session_layer() {
    use tower_sessions::{MemoryStore, SessionManagerLayer};

    let issuer = spawn_stub_idp().await;
    let app = app_with(&issuer, |router| {
        router.with_session_layer(
            SessionManagerLayer::new(MemoryStore::default())
                .with_name("app_sid")
                .with_secure(false),
        )
    })
    .await;
    let response = app
        .oneshot(browser_get("/auth/login?return_to=%2Fdashboard"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);

    let cookies: Vec<_> = response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|v| v.to_str().unwrap())
        .collect();
    assert_eq!(cookies.len(), 1, "{cookies:?}");
    assert!(cookies[0].starts_with("app_sid="), "{cookies:?}");
    assert!(cookies[0].contains("Max-Age=120"), "{cookies:?}");
}
