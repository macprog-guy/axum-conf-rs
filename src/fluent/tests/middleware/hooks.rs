//! Guarantees of the public middleware slots (`with_middleware_at`).

#[cfg(feature = "session")]
use crate::AuthenticatedIdentity;
use crate::{Config, FluentRouter, HttpMiddleware, HttpMiddlewareConfig, MiddlewareSlot};
use axum::{
    Router, body::Body, extract::Request, http::StatusCode, middleware::Next, response::Response,
    routing::get,
};
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

/// What a hook could see when it ran.
#[cfg(feature = "session")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Seen {
    identity: bool,
    session: bool,
    request_id: bool,
    in_request_span: bool,
}

/// `admin:pw` as a Basic credential.
const BASIC: &str = "Basic YWRtaW46cHc=";

fn config() -> Config {
    let mut config: Config = r#"
[http]
max_payload_size_bytes = "1KiB"
[http.basic_auth]
mode = "basic"
[[http.basic_auth.users]]
username = "admin"
password = "pw"
"#
    .parse()
    .unwrap();
    config.http.with_metrics = false;
    config.http.middleware = Some(HttpMiddlewareConfig::Exclude(vec![
        HttpMiddleware::RateLimiting,
    ]));
    config
}

#[cfg(feature = "session")]
fn observe(
    slot: MiddlewareSlot,
    log: Arc<Mutex<Vec<(MiddlewareSlot, Seen)>>>,
) -> impl Fn(Request, Next) -> std::pin::Pin<Box<dyn std::future::Future<Output = Response> + Send>>
+ Clone
+ Send
+ Sync
+ 'static {
    move |request: Request, next: Next| {
        let log = log.clone();
        Box::pin(async move {
            let seen = Seen {
                identity: AuthenticatedIdentity::from_extensions_ref(request.extensions())
                    .is_some(),
                #[cfg(feature = "session")]
                session: request
                    .extensions()
                    .get::<tower_sessions::Session>()
                    .is_some(),
                #[cfg(not(feature = "session"))]
                session: false,
                request_id: request.headers().contains_key("x-request-id"),
                in_request_span: request
                    .extensions()
                    .get::<crate::fluent::observability::RequestSpan>()
                    .is_some(),
            };
            log.lock().unwrap().push((slot, seen));
            next.run(request).await
        })
    }
}

#[cfg(feature = "session")]
#[tokio::test]
async fn each_slot_sees_what_it_promises() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut router = FluentRouter::without_state(config())
        .unwrap()
        .route("/x", get(|| async { "ok" }));
    for slot in MiddlewareSlot::ALL {
        router = router.with_middleware_fn_at(slot, observe(slot, log.clone()));
    }
    let app = router.setup_middleware().await.unwrap().into_inner();

    let response = app
        .oneshot(
            Request::builder()
                .uri("/x")
                .header("authorization", BASIC)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let log = log.lock().unwrap().clone();
    let order: Vec<_> = log.iter().map(|(slot, _)| *slot).collect();
    // Outermost runs first.
    assert_eq!(
        order,
        vec![
            MiddlewareSlot::Edge,
            MiddlewareSlot::InsideRequestSpan,
            MiddlewareSlot::BeforeSession,
            MiddlewareSlot::AfterSession,
            MiddlewareSlot::AfterAuth,
        ]
    );
    let seen = |slot| log.iter().find(|(s, _)| *s == slot).unwrap().1;
    let s = |identity, session, request_id, in_request_span| Seen {
        identity,
        session,
        request_id,
        in_request_span,
    };
    assert_eq!(seen(MiddlewareSlot::Edge), s(false, false, true, false));
    assert_eq!(
        seen(MiddlewareSlot::InsideRequestSpan),
        s(false, false, true, true)
    );
    assert_eq!(
        seen(MiddlewareSlot::BeforeSession),
        s(false, false, true, true)
    );
    assert_eq!(
        seen(MiddlewareSlot::AfterSession),
        s(false, true, true, true)
    );
    assert_eq!(seen(MiddlewareSlot::AfterAuth), s(true, true, true, true));
}

#[tokio::test]
async fn a_panicking_hook_is_caught_in_every_slot() {
    async fn boom(_request: Request, _next: Next) -> Response {
        panic!("hook panic")
    }
    for slot in MiddlewareSlot::ALL {
        let mut config = config();
        config.http.basic_auth = None;
        let app = FluentRouter::without_state(config)
            .unwrap()
            .route("/x", get(|| async { "ok" }))
            .with_middleware_fn_at(slot, boom)
            .setup_middleware()
            .await
            .unwrap()
            .into_inner();
        let response = app
            .oneshot(Request::builder().uri("/x").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::INTERNAL_SERVER_ERROR,
            "{slot:?}"
        );
    }
}

#[tokio::test]
async fn hooks_in_one_slot_apply_in_registration_order() {
    let log = Arc::new(Mutex::new(Vec::<&'static str>::new()));
    let tag = |name: &'static str| {
        let log = log.clone();
        move |request: Request, next: Next| {
            let log = log.clone();
            async move {
                log.lock().unwrap().push(name);
                next.run(request).await
            }
        }
    };
    let mut config = config();
    config.http.basic_auth = None;
    let app = FluentRouter::without_state(config)
        .unwrap()
        .route("/x", get(|| async { "ok" }))
        .with_middleware_fn_at(MiddlewareSlot::Edge, tag("first"))
        .with_middleware_fn_at(MiddlewareSlot::Edge, tag("second"))
        .setup_middleware()
        .await
        .unwrap()
        .into_inner();
    app.oneshot(Request::builder().uri("/x").body(Body::empty()).unwrap())
        .await
        .unwrap();
    // The first registered is the innermost, so it runs last.
    assert_eq!(*log.lock().unwrap(), vec!["second", "first"]);
}

#[tokio::test]
async fn hooks_registered_after_setup_are_ignored() {
    async fn reject(_request: Request, _next: Next) -> Response {
        Response::builder()
            .status(StatusCode::IM_A_TEAPOT)
            .body(Body::empty())
            .unwrap()
    }
    let mut config = config();
    config.http.basic_auth = None;
    let app = FluentRouter::without_state(config)
        .unwrap()
        .route("/x", get(|| async { "ok" }))
        .setup_middleware()
        .await
        .unwrap()
        .with_middleware_fn_at(MiddlewareSlot::Edge, reject)
        .into_inner();
    let response = app
        .oneshot(Request::builder().uri("/x").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn after_auth_hook_without_routes_is_skipped() {
    async fn reject(_request: Request, _next: Next) -> Response {
        Response::builder()
            .status(StatusCode::IM_A_TEAPOT)
            .body(Body::empty())
            .unwrap()
    }
    let mut config = config();
    config.http.basic_auth = None;
    // No routes before setup_middleware(): must not panic.
    let app = FluentRouter::without_state(config)
        .unwrap()
        .with_middleware_fn_at(MiddlewareSlot::AfterAuth, reject)
        .setup_middleware()
        .await
        .unwrap()
        .merge(Router::new().route("/x", get(|| async { "ok" })))
        .into_inner();
    let response = app
        .oneshot(Request::builder().uri("/x").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

/// Regression: the `user` span field was never recorded for route-layer auth,
/// because the recorder ran before authentication.
#[cfg(feature = "basic-auth")]
#[tokio::test]
async fn user_is_recorded_on_the_request_span() {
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

    let captured = Captured::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(captured.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    // Callsite interest is cached process-wide; other tests running without a
    // subscriber can leave this test's spans disabled unless it is rebuilt.
    tracing::callsite::rebuild_interest_cache();

    let app = FluentRouter::without_state(config())
        .unwrap()
        .route(
            "/x",
            get(|| async {
                tracing::warn!("in handler");
                "ok"
            }),
        )
        .setup_middleware()
        .await
        .unwrap()
        .into_inner();
    let response = app
        .oneshot(
            Request::builder()
                .uri("/x")
                .header("authorization", BASIC)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let logs = String::from_utf8_lossy(&captured.0.lock().unwrap()).into_owned();
    let line = logs
        .lines()
        .find(|l| l.contains("in handler"))
        .expect("handler event");
    assert!(line.contains("user=admin"), "{line}");
}
