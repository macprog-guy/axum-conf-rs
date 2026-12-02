//! Ends long-lived streaming responses when shutdown begins.
//!
//! Graceful shutdown waits for in-flight responses to finish, and an SSE or
//! Datastar stream never finishes on its own, so one open stream used to hold
//! the server until `shutdown_timeout`, after which every request was dropped.
//! This layer ends only streaming responses — `text/event-stream`, or any
//! response carrying [`LongLivedStream`] — `shutdown_stream_cutoff` after
//! shutdown is initiated. The body ends cleanly (the chunked terminator is
//! sent), so `EventSource` and Datastar clients reconnect, ideally to another
//! instance. Ordinary requests keep draining.

use axum::{
    body::{Body, Bytes, HttpBody},
    extract::Request,
    http::header,
    middleware::Next,
    response::Response,
};
use std::{
    future::Future,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};
use tokio_util::sync::CancellationToken;

/// Response extension marking a streaming body that should end when shutdown
/// begins, like `text/event-stream` responses do (for NDJSON or other
/// long-lived streams).
///
/// ```rust,ignore
/// let mut response = Body::from_stream(my_stream).into_response();
/// response.extensions_mut().insert(axum_conf::LongLivedStream);
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LongLivedStream;

/// A body that ends when `shutdown` completes.
struct CutoffBody {
    inner: Body,
    shutdown: Pin<Box<dyn Future<Output = ()> + Send>>,
    done: bool,
}

impl HttpBody for CutoffBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        if self.done {
            return Poll::Ready(None);
        }
        if self.shutdown.as_mut().poll(cx).is_ready() {
            self.done = true;
            tracing::debug!("streaming response ended for shutdown");
            return Poll::Ready(None);
        }
        Pin::new(&mut self.inner).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.done || self.inner.is_end_stream()
    }
}

fn is_streaming(response: &Response) -> bool {
    response.extensions().get::<LongLivedStream>().is_some()
        || response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| {
                ct.trim_start()
                    .to_ascii_lowercase()
                    .starts_with("text/event-stream")
            })
}

pub(crate) async fn stream_cutoff_middleware(
    token: CancellationToken,
    cutoff: Duration,
    request: Request,
    next: Next,
) -> Response {
    let response = next.run(request).await;
    if !is_streaming(&response) {
        return response;
    }
    response.map(|inner| {
        Body::new(CutoffBody {
            inner,
            shutdown: Box::pin(async move {
                token.cancelled_owned().await;
                tokio::time::sleep(cutoff).await;
            }),
            done: false,
        })
    })
}

impl<State> super::router::FluentRouter<State>
where
    State: Clone + Send + Sync + 'static,
{
    /// Ends streaming responses `shutdown_stream_cutoff` after shutdown begins
    /// (see [`LongLivedStream`]). A no-op when the cutoff is `"off"`.
    #[must_use]
    pub fn setup_stream_cutoff(mut self) -> Self {
        let Some(cutoff) = self.config.http.shutdown_stream_cutoff else {
            return self;
        };
        if !self.is_middleware_enabled(crate::HttpMiddleware::StreamCutoff) {
            return self;
        }
        tracing::trace!(?cutoff, "StreamCutoff middleware enabled");
        let token = self.shutdown_notifier.cancellation_token();
        self.inner = self
            .inner
            .layer(axum::middleware::from_fn(move |request, next| {
                stream_cutoff_middleware(token.clone(), cutoff, request, next)
            }));
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, response::IntoResponse, routing::get};
    use std::convert::Infallible;
    use tower::ServiceExt;

    /// An endless SSE body: one event per 100 ms.
    struct Endless(tokio::time::Interval);

    impl HttpBody for Endless {
        type Data = Bytes;
        type Error = Infallible;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<Option<Result<http_body::Frame<Bytes>, Infallible>>> {
            self.0.poll_tick(cx).map(|_| {
                Some(Ok(http_body::Frame::data(Bytes::from_static(
                    b"data: tick\n\n",
                ))))
            })
        }
    }

    fn endless() -> Body {
        Body::new(Endless(tokio::time::interval(Duration::from_millis(100))))
    }

    fn app(token: CancellationToken, cutoff: Duration) -> Router {
        Router::new()
            .route(
                "/sse",
                get(|| async {
                    ([(header::CONTENT_TYPE, "text/event-stream")], endless()).into_response()
                }),
            )
            .route(
                "/marked",
                get(|| async {
                    let mut r = endless().into_response();
                    r.extensions_mut().insert(LongLivedStream);
                    r
                }),
            )
            .route("/plain", get(|| async { "plain" }))
            .layer(axum::middleware::from_fn(move |req, next| {
                stream_cutoff_middleware(token.clone(), cutoff, req, next)
            }))
    }

    async fn read_to_end(body: Body) -> usize {
        axum::body::to_bytes(body, usize::MAX).await.unwrap().len()
    }

    #[tokio::test(start_paused = true)]
    async fn sse_ends_after_the_cutoff_once_shutdown_begins() {
        let token = CancellationToken::new();
        let response = app(token.clone(), Duration::from_secs(2))
            .oneshot(Request::builder().uri("/sse").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let reader = tokio::spawn(read_to_end(response.into_body()));

        tokio::time::sleep(Duration::from_secs(5)).await;
        assert!(!reader.is_finished(), "stream must run until shutdown");

        let started = tokio::time::Instant::now();
        token.cancel();
        let bytes = reader.await.unwrap();
        assert!(bytes > 0);
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_secs(2) && elapsed < Duration::from_secs(3),
            "{elapsed:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn marked_streams_end_too() {
        let token = CancellationToken::new();
        let response = app(token.clone(), Duration::ZERO)
            .oneshot(
                Request::builder()
                    .uri("/marked")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let reader = tokio::spawn(read_to_end(response.into_body()));
        tokio::time::sleep(Duration::from_secs(1)).await;
        token.cancel();
        tokio::time::timeout(Duration::from_secs(1), reader)
            .await
            .expect("stream ended")
            .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn streams_started_after_shutdown_end_immediately() {
        let token = CancellationToken::new();
        token.cancel();
        let response = app(token, Duration::ZERO)
            .oneshot(Request::builder().uri("/sse").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(read_to_end(response.into_body()).await, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn ordinary_responses_are_untouched() {
        let token = CancellationToken::new();
        token.cancel();
        let response = app(token, Duration::ZERO)
            .oneshot(
                Request::builder()
                    .uri("/plain")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(read_to_end(response.into_body()).await, 5);
    }
}
