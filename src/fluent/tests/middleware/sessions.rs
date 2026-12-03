#![cfg(feature = "session")]

use crate::{Config, FluentRouter, HttpMiddleware};
use axum::{
    body::Body,
    http::{Request, StatusCode, header},
    response::IntoResponse,
    routing::get,
};
// use testcontainers_modules::{postgres, testcontainers::runners::AsyncRunner};
use tower::ServiceExt;

async fn session_handler(
    session: tower_sessions::Session,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    let counter: i32 = session.get("counter").await.unwrap().unwrap_or(0);
    let new_counter = counter + 1;
    session
        .insert("counter", new_counter)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(format!("Counter: {}", new_counter))
}

#[tokio::test]
async fn test_memory_session_basic() {
    // Create config with memory session (default)
    let config = Config::new().with_excluded_middlewares(vec![HttpMiddleware::RateLimiting]); // Disable rate limiting for tests (requires ConnectInfo which isn't available in oneshot tests)
    // Disable rate limiting for tests (oneshot() doesn't provide ConnectInfo<SocketAddr>)

    // Create router with session handling
    let app = FluentRouter::without_state(config)
        .unwrap()
        .route("/counter", get(session_handler))
        .setup_session_handling()
        .await
        .unwrap()
        .into_inner();

    // First request - should create a session and return counter=1
    let response1 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/counter")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    eprintln!("Response1: {:?} = {:?}", response1, response1.body());
    assert_eq!(response1.status(), StatusCode::OK);

    // Extract session cookie
    let session_cookie = response1
        .headers()
        .get(header::SET_COOKIE)
        .expect("Session cookie should be set")
        .to_str()
        .unwrap()
        .to_string();

    let body1 = axum::body::to_bytes(response1.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(body1, "Counter: 1");

    // Second request with the same cookie - should increment counter to 2
    let response2 = app
        .oneshot(
            Request::builder()
                .uri("/counter")
                .header(header::COOKIE, session_cookie.split(';').next().unwrap())
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response2.status(), StatusCode::OK);
    let body2 = axum::body::to_bytes(response2.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(body2, "Counter: 2");
}

async fn rotate_handler(
    session: tower_sessions::Session,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    session
        .cycle_id()
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok("rotated")
}

/// Sends `GET <uri>` with an optional cookie; returns (set-cookie pair, body).
async fn request(app: &axum::Router, uri: &str, cookie: Option<&str>) -> (Option<String>, String) {
    let mut builder = Request::builder().uri(uri);
    if let Some(cookie) = cookie {
        builder = builder.header(header::COOKIE, cookie);
    }
    let response = app
        .clone()
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let set_cookie = response
        .headers()
        .get(header::SET_COOKIE)
        .map(|v| v.to_str().unwrap().split(';').next().unwrap().to_string());
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (set_cookie, String::from_utf8_lossy(&body).into_owned())
}

/// `Session::cycle_id()` (as called by the OIDC callback) issues a new id, keeps
/// the session data, and invalidates the old id.
#[tokio::test]
async fn test_memory_session_cycle_id_rotates_and_keeps_data() {
    let config = Config::new().with_excluded_middlewares(vec![HttpMiddleware::RateLimiting]);
    let app = FluentRouter::without_state(config)
        .unwrap()
        .route("/counter", get(session_handler))
        .route("/rotate", get(rotate_handler))
        .setup_session_handling()
        .await
        .unwrap()
        .into_inner();

    let (cookie, body) = request(&app, "/counter", None).await;
    assert_eq!(body, "Counter: 1");
    let old_cookie = cookie.expect("session cookie should be set");

    let (new_cookie, body) = request(&app, "/rotate", Some(&old_cookie)).await;
    assert_eq!(body, "rotated");
    let new_cookie = new_cookie.expect("rotation should issue a new cookie");
    assert_ne!(old_cookie, new_cookie, "session id must change");

    // Data carried over to the new id.
    let (_, body) = request(&app, "/counter", Some(&new_cookie)).await;
    assert_eq!(body, "Counter: 2");

    // The old id no longer resolves to the session (a fresh one starts at 1).
    let (_, body) = request(&app, "/counter", Some(&old_cookie)).await;
    assert_eq!(body, "Counter: 1", "the old session id must be invalidated");
}

// ---------------------------------------------------------------------------
// Replacing or removing the session layer (`with_session_store`,
// `with_session_layer`, `exclude = ["session"]`).
// ---------------------------------------------------------------------------

use crate::MiddlewareSlot;
use axum::middleware::Next;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tower_sessions::{
    MemoryStore, Session, SessionManagerLayer, SessionStore,
    session::{Id, Record},
    session_store,
};

/// A `MemoryStore` that counts the records written to it.
#[derive(Debug, Clone, Default)]
struct CountingStore {
    inner: MemoryStore,
    writes: Arc<AtomicUsize>,
}

impl CountingStore {
    fn writes(&self) -> usize {
        self.writes.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl SessionStore for CountingStore {
    async fn create(&self, record: &mut Record) -> session_store::Result<()> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        self.inner.create(record).await
    }
    async fn save(&self, record: &Record) -> session_store::Result<()> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        self.inner.save(record).await
    }
    async fn load(&self, id: &Id) -> session_store::Result<Option<Record>> {
        self.inner.load(id).await
    }
    async fn delete(&self, id: &Id) -> session_store::Result<()> {
        self.inner.delete(id).await
    }
}

/// Config for driving the full `setup_middleware()` stack with `oneshot()`.
fn stack_config(excluded: Vec<HttpMiddleware>) -> Config {
    let mut config = Config::new()
        .with_excluded_middlewares([vec![HttpMiddleware::RateLimiting], excluded].concat());
    config.http.with_metrics = false;
    config
}

/// An `AfterSession` hook that marks the session it sees. If the handler sees the
/// mark, hook and handler share one session layer, installed outside the hook.
async fn mark_session(request: Request<Body>, next: Next) -> axum::response::Response {
    if let Some(session) = request.extensions().get::<Session>() {
        session.insert("marked", true).await.unwrap();
    }
    next.run(request).await
}

/// Reports what the handler sees: no session, or the hook's mark and a counter.
async fn report(request: Request<Body>) -> String {
    let Some(session) = request.extensions().get::<Session>() else {
        return "no session".to_string();
    };
    let marked: bool = session.get("marked").await.unwrap().unwrap_or(false);
    let counter: i32 = session.get("counter").await.unwrap().unwrap_or(0) + 1;
    session.insert("counter", counter).await.unwrap();
    format!("marked={marked} counter={counter}")
}

/// All `Set-Cookie` headers of a response, as `name=value` pairs, and its body.
async fn get_all_cookies(
    app: &axum::Router,
    uri: &str,
    cookie: Option<&str>,
) -> (Vec<String>, String) {
    let mut builder = Request::builder().uri(uri);
    if let Some(cookie) = cookie {
        builder = builder.header(header::COOKIE, cookie);
    }
    let response = app
        .clone()
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let cookies = response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|v| v.to_str().unwrap().split(';').next().unwrap().to_string())
        .collect();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (cookies, String::from_utf8_lossy(&body).into_owned())
}

#[tokio::test]
async fn custom_store_replaces_the_configured_one_at_the_session_position() {
    let store = CountingStore::default();
    let app = FluentRouter::without_state(stack_config(vec![]))
        .unwrap()
        .route("/report", get(report))
        .with_session_store(store.clone())
        .with_middleware_fn_at(MiddlewareSlot::AfterSession, mark_session)
        .setup_middleware()
        .await
        .unwrap()
        .into_inner();

    let (cookies, body) = get_all_cookies(&app, "/report", None).await;
    assert_eq!(
        body, "marked=true counter=1",
        "one session, wrapping the hook"
    );
    assert_eq!(cookies.len(), 1, "a single session cookie: {cookies:?}");
    assert!(
        cookies[0].starts_with("id="),
        "config cookie name: {cookies:?}"
    );
    assert!(store.writes() > 0, "the custom store must hold the session");

    let (_, body) = get_all_cookies(&app, "/report", Some(&cookies[0])).await;
    assert_eq!(body, "marked=true counter=2", "the session persists");
}

#[tokio::test]
async fn custom_layer_is_used_as_given() {
    let store = CountingStore::default();
    let layer = SessionManagerLayer::new(store.clone())
        .with_name("app_sid")
        .with_secure(false);
    let app = FluentRouter::without_state(stack_config(vec![]))
        .unwrap()
        .route("/report", get(report))
        .with_session_layer(layer)
        .with_middleware_fn_at(MiddlewareSlot::AfterSession, mark_session)
        .setup_middleware()
        .await
        .unwrap()
        .into_inner();

    let (cookies, body) = get_all_cookies(&app, "/report", None).await;
    assert_eq!(
        body, "marked=true counter=1",
        "one session, wrapping the hook"
    );
    assert_eq!(cookies.len(), 1, "a single session cookie: {cookies:?}");
    assert!(
        cookies[0].starts_with("app_sid="),
        "layer's cookie name: {cookies:?}"
    );
    assert!(
        store.writes() > 0,
        "the layer's store must hold the session"
    );

    let (_, body) = get_all_cookies(&app, "/report", Some(&cookies[0])).await;
    assert_eq!(body, "marked=true counter=2", "the session persists");
}

#[tokio::test]
async fn excluding_session_installs_no_session_layer() {
    let store = CountingStore::default();
    let app = FluentRouter::without_state(stack_config(vec![HttpMiddleware::Session]))
        .unwrap()
        .route("/report", get(report))
        // Excluding `session` wins over a registered store.
        .with_session_store(store.clone())
        .setup_middleware()
        .await
        .unwrap()
        .into_inner();

    let (cookies, body) = get_all_cookies(&app, "/report", None).await;
    assert_eq!(body, "no session");
    assert!(cookies.is_empty(), "no session cookie: {cookies:?}");
    assert_eq!(store.writes(), 0);
}

/// A session system not built on `tower_sessions`, installed where the built-in
/// session layer would be.
#[tokio::test]
async fn own_session_middleware_at_before_session_slot() {
    #[derive(Clone)]
    struct OwnSession(&'static str);

    async fn own_session(mut request: Request<Body>, next: Next) -> axum::response::Response {
        request.extensions_mut().insert(OwnSession("own"));
        next.run(request).await
    }
    async fn handler(request: Request<Body>) -> String {
        let own = request.extensions().get::<OwnSession>().map(|s| s.0);
        let builtin = request.extensions().get::<Session>().is_some();
        format!("own={own:?} builtin={builtin}")
    }

    let app = FluentRouter::without_state(stack_config(vec![HttpMiddleware::Session]))
        .unwrap()
        .route("/", get(handler))
        .with_middleware_fn_at(MiddlewareSlot::BeforeSession, own_session)
        .setup_middleware()
        .await
        .unwrap()
        .into_inner();

    let (cookies, body) = get_all_cookies(&app, "/", None).await;
    assert_eq!(body, r#"own=Some("own") builtin=false"#);
    assert!(cookies.is_empty(), "{cookies:?}");
}

#[tokio::test]
async fn session_store_registered_after_setup_is_ignored() {
    let store = CountingStore::default();
    let app = FluentRouter::without_state(stack_config(vec![]))
        .unwrap()
        .route("/report", get(report))
        .setup_session_handling()
        .await
        .unwrap()
        .with_session_store(store.clone())
        // A second call installs nothing either.
        .setup_session_handling()
        .await
        .unwrap()
        .into_inner();

    let (cookies, body) = get_all_cookies(&app, "/report", None).await;
    assert_eq!(body, "marked=false counter=1");
    assert_eq!(cookies.len(), 1, "{cookies:?}");
    assert_eq!(store.writes(), 0, "the late store must not be used");
}

const UNAPPLIED_WARNING: &str = "setup_session_handling() never ran";

fn test_config() -> Config {
    Config::new().with_excluded_middlewares(vec![HttpMiddleware::RateLimiting])
}

#[tokio::test]
#[tracing_test::traced_test]
async fn test_unapplied_session_store_warns_once() {
    let _ = FluentRouter::without_state(test_config())
        .unwrap()
        .with_session_store(tower_sessions::MemoryStore::default())
        .into_inner();

    logs_assert(|lines: &[&str]| {
        let n = lines
            .iter()
            .filter(|l| l.contains(UNAPPLIED_WARNING))
            .count();
        if n == 1 {
            Ok(())
        } else {
            Err(format!("expected exactly 1 warning, found {n}"))
        }
    });
}

#[tokio::test]
#[tracing_test::traced_test]
async fn test_applied_session_store_does_not_warn() {
    let _ = FluentRouter::without_state(test_config())
        .unwrap()
        .with_session_store(tower_sessions::MemoryStore::default())
        .setup_session_handling()
        .await
        .unwrap()
        .into_inner();

    assert!(!logs_contain(UNAPPLIED_WARNING));
}

#[tokio::test]
#[tracing_test::traced_test]
async fn test_no_session_store_does_not_warn() {
    let _ = FluentRouter::without_state(test_config())
        .unwrap()
        .into_inner();

    assert!(!logs_contain(UNAPPLIED_WARNING));
}

#[tokio::test]
#[tracing_test::traced_test]
async fn test_start_warns_on_unapplied_session_store() {
    let mut config = test_config();
    config.http.bind_port = 0;
    let router = FluentRouter::without_state(config)
        .unwrap()
        .with_session_store(tower_sessions::MemoryStore::default());
    let handle = tokio::spawn(router.start());
    for _ in 0..100 {
        if logs_contain("Waiting for connections") || handle.is_finished() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    handle.abort();

    assert!(logs_contain(UNAPPLIED_WARNING));
    assert!(logs_contain("Waiting for connections"));
}
