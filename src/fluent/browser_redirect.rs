//! Browser login redirect middleware.
//!
//! When OIDC auth code flow is enabled with `auto_redirect_to_login = true`,
//! this middleware redirects unauthenticated browser **page navigations** to the
//! login route. It runs after all auth middleware so that `AuthenticatedIdentity`
//! is already resolved (from Bearer tokens, sessions, or Basic Auth).
//!
//! The redirect never writes to the session: the original URL travels to the
//! login route as `?return_to=…`, and only the login route (which must store its
//! PKCE state anyway) creates a session. Crawlers and asset requests therefore
//! no longer leave a session record behind.

use axum::{
    extract::Request,
    http::{HeaderMap, Method, header},
    middleware::Next,
    response::{IntoResponse, Redirect, Response},
};
use std::sync::Arc;

use crate::AuthenticatedIdentity;

/// Query parameter carrying the original URL to the login route.
pub(crate) const RETURN_TO_PARAM: &str = "return_to";

/// Configuration for the browser redirect middleware.
#[derive(Clone)]
pub(crate) struct BrowserRedirectConfig {
    pub login_route: String,
    pub skip_paths: Vec<String>,
    /// Lower-case file extensions (no dot) that are never redirected.
    pub skip_extensions: Vec<String>,
}

/// `true` when the request is a top-level page navigation by a browser.
///
/// Uses Fetch Metadata when present (`Sec-Fetch-Mode: navigate` and, if sent,
/// `Sec-Fetch-Dest: document`), else falls back to `Accept: text/html`.
fn is_page_navigation(headers: &HeaderMap) -> bool {
    let get = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    match get("sec-fetch-mode") {
        Some(mode) => {
            mode.eq_ignore_ascii_case("navigate")
                && get("sec-fetch-dest").is_none_or(|dest| dest.eq_ignore_ascii_case("document"))
        }
        None => get(header::ACCEPT.as_str()).is_some_and(|accept| accept.contains("text/html")),
    }
}

/// `true` for script-driven requests (Datastar, fetch/XHR libraries), which
/// should get the auth layer's 401 rather than a redirect to an HTML page.
fn is_script_request(headers: &HeaderMap) -> bool {
    headers.contains_key("datastar-request") || headers.contains_key("x-requested-with")
}

/// `true` when the last path segment has one of the asset extensions.
fn has_asset_extension(path: &str, extensions: &[String]) -> bool {
    let segment = path.rsplit('/').next().unwrap_or_default();
    segment
        .rsplit_once('.')
        .is_some_and(|(_, ext)| extensions.iter().any(|e| e.eq_ignore_ascii_case(ext)))
}

/// Builds `login_route?return_to=<original>` (or the bare login route for `/`).
fn login_location(login_route: &str, original: &str) -> String {
    if original == "/" {
        return login_route.to_string();
    }
    let encoded: String = url::form_urlencoded::byte_serialize(original.as_bytes()).collect();
    let separator = if login_route.contains('?') { '&' } else { '?' };
    format!("{login_route}{separator}{RETURN_TO_PARAM}={encoded}")
}

/// Middleware that redirects unauthenticated browser navigations to the OIDC login route.
///
/// Pass-through conditions (does NOT redirect):
/// 1. `AuthenticatedIdentity` already in extensions (user is authenticated)
/// 2. Method other than `GET` / `HEAD`
/// 3. Request path matches a skip path (login/callback/logout, health, metrics, static dirs)
/// 4. Request path ends in an asset extension (`.js`, `.css`, `.png`, …)
/// 5. Request has an `Authorization` header (let auth layers handle it)
/// 6. Script-driven request (`datastar-request` or `X-Requested-With` header)
/// 7. Not a page navigation (see [`is_page_navigation`])
pub(crate) async fn browser_redirect_middleware(
    config: Arc<BrowserRedirectConfig>,
    request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path();
    let pass_through = AuthenticatedIdentity::present_in(request.extensions())
        || !matches!(*request.method(), Method::GET | Method::HEAD)
        || config.skip_paths.iter().any(|skip| path.starts_with(skip))
        || has_asset_extension(path, &config.skip_extensions)
        || request.headers().contains_key(header::AUTHORIZATION)
        || is_script_request(request.headers())
        || !is_page_navigation(request.headers());
    if pass_through {
        return next.run(request).await;
    }

    // `path_and_query` is already a same-origin relative path; validate it anyway
    // (defense in depth). The login route validates it again before storing it.
    let original_url = request
        .uri()
        .path_and_query()
        .map(|pq| pq.to_string())
        .filter(|url| crate::utils::is_safe_local_path(url))
        .unwrap_or_else(|| "/".to_string());

    Redirect::temporary(&login_location(&config.login_route, &original_url)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::http::StatusCode;
    use axum::routing::get;
    use tower::ServiceExt;

    fn test_config() -> Arc<BrowserRedirectConfig> {
        Arc::new(BrowserRedirectConfig {
            login_route: "/auth/login".to_string(),
            skip_paths: vec![
                "/auth/".to_string(),
                "/live".to_string(),
                "/ready".to_string(),
                "/metrics".to_string(),
            ],
            skip_extensions: vec!["js".to_string(), "css".to_string(), "png".to_string()],
        })
    }

    /// Build a router with the browser redirect middleware applied.
    fn test_router() -> Router {
        let config = test_config();
        Router::new()
            .route("/dashboard", get(|| async { "ok" }).post(|| async { "ok" }))
            .route("/app.js", get(|| async { "ok" }))
            .route("/api/data", get(|| async { "ok" }))
            .route("/live", get(|| async { "ok" }))
            .route("/ready", get(|| async { "ok" }))
            .route("/metrics", get(|| async { "ok" }))
            .route("/auth/login", get(|| async { "login page" }))
            .route_layer(axum::middleware::from_fn(move |request, next| {
                let config = Arc::clone(&config);
                browser_redirect_middleware(config, request, next)
            }))
    }

    /// Helper to build a request with given path and optional headers.
    fn build_request(
        path: &str,
        accept: Option<&str>,
        auth: Option<&str>,
    ) -> http::Request<axum::body::Body> {
        let mut builder = http::Request::builder().uri(path);
        if let Some(accept) = accept {
            builder = builder.header(header::ACCEPT, accept);
        }
        if let Some(auth) = auth {
            builder = builder.header(header::AUTHORIZATION, auth);
        }
        builder.body(axum::body::Body::empty()).unwrap()
    }

    #[tokio::test]
    async fn test_skip_path_passes_through() {
        let app = test_router();
        let response = app
            .oneshot(build_request("/auth/login", Some("text/html"), None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_authorization_header_passes_through() {
        let app = test_router();
        let response = app
            .oneshot(build_request(
                "/dashboard",
                Some("text/html"),
                Some("Bearer token123"),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_api_request_passes_through() {
        let app = test_router();
        let response = app
            .oneshot(build_request("/api/data", Some("application/json"), None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_no_accept_header_passes_through() {
        let app = test_router();
        let response = app
            .oneshot(build_request("/dashboard", None, None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_unauthenticated_browser_redirects() {
        let app = test_router();
        let response = app
            .oneshot(build_request("/dashboard", Some("text/html"), None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
        assert_eq!(
            response.headers().get(header::LOCATION).unwrap(),
            "/auth/login?return_to=%2Fdashboard"
        );
    }

    #[tokio::test]
    async fn test_redirect_carries_return_to() {
        let app = test_router();
        let response = app
            .oneshot(build_request(
                "/dashboard?tab=a&x=1",
                Some("text/html"),
                None,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
        assert_eq!(
            response.headers().get(header::LOCATION).unwrap(),
            "/auth/login?return_to=%2Fdashboard%3Ftab%3Da%26x%3D1"
        );
    }

    #[tokio::test]
    async fn test_redirect_never_creates_a_session() {
        use tower_sessions::{MemoryStore, SessionManagerLayer};
        let app = test_router().layer(SessionManagerLayer::new(MemoryStore::default()));
        let response = app
            .oneshot(build_request("/dashboard", Some("text/html"), None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
        assert!(response.headers().get(header::SET_COOKIE).is_none());
    }

    #[tokio::test]
    async fn test_asset_request_passes_through() {
        let app = test_router();
        let response = app
            .oneshot(build_request("/app.js", Some("text/html"), None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_non_get_passes_through() {
        let app = test_router();
        let mut request = build_request("/dashboard", Some("text/html"), None);
        *request.method_mut() = http::Method::POST;
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_datastar_and_xhr_pass_through() {
        for header_name in ["datastar-request", "x-requested-with"] {
            let mut request = build_request("/dashboard", Some("text/html"), None);
            request
                .headers_mut()
                .insert(header_name, http::HeaderValue::from_static("true"));
            let response = test_router().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{header_name}");
        }
    }

    #[tokio::test]
    async fn test_fetch_metadata_decides_navigation() {
        let with = |mode: &str, dest: Option<&str>| {
            let mut request = build_request("/dashboard", Some("text/html"), None);
            request
                .headers_mut()
                .insert("sec-fetch-mode", http::HeaderValue::from_str(mode).unwrap());
            if let Some(dest) = dest {
                request
                    .headers_mut()
                    .insert("sec-fetch-dest", http::HeaderValue::from_str(dest).unwrap());
            }
            request
        };
        // A navigation to a document redirects.
        let response = test_router()
            .oneshot(with("navigate", Some("document")))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
        // An iframe navigation or a fetch does not, even with text/html in Accept.
        for (mode, dest) in [
            ("navigate", Some("iframe")),
            ("cors", Some("empty")),
            ("no-cors", None),
        ] {
            let response = test_router().oneshot(with(mode, dest)).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{mode} {dest:?}");
        }
    }

    #[test]
    fn test_login_location() {
        assert_eq!(login_location("/auth/login", "/"), "/auth/login");
        assert_eq!(
            login_location("/auth/login?x=1", "/a b"),
            "/auth/login?x=1&return_to=%2Fa+b"
        );
    }

    #[tokio::test]
    async fn test_health_endpoint_passes_through() {
        let app = test_router();
        let response = app
            .oneshot(build_request("/live", Some("text/html"), None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_metrics_endpoint_passes_through() {
        let app = test_router();
        let response = app
            .oneshot(build_request("/metrics", Some("text/html"), None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_authenticated_request_passes_through() {
        // Build a router that injects identity before the redirect middleware
        let config = test_config();
        let app = Router::new()
            .route("/dashboard", get(|| async { "ok" }))
            .route_layer(axum::middleware::from_fn({
                let config = Arc::clone(&config);
                move |request, next| {
                    let config = Arc::clone(&config);
                    browser_redirect_middleware(config, request, next)
                }
            }))
            .layer(axum::middleware::from_fn(
                |mut request: Request, next: Next| async move {
                    request.extensions_mut().insert(AuthenticatedIdentity {
                        method: crate::AuthMethod::Oidc,
                        user: "test-user".to_string(),
                        email: None,
                        groups: vec![],
                        roles: vec![],
                        preferred_username: None,
                        access_token: None,
                    });
                    next.run(request).await
                },
            ));

        let response = app
            .oneshot(build_request("/dashboard", Some("text/html"), None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }
}
