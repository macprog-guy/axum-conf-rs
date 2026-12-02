//! Public hooks for inserting application middleware at a stable position in
//! the stack built by [`FluentRouter::setup_middleware`].
//!
//! Without hooks an application can either give up `setup_middleware()` and
//! call every `setup_*` method by hand, or call `.layer()` afterwards, which
//! puts the layer outside everything, including panic recovery. A
//! [`MiddlewareSlot`] names a position whose guarantees (what has already run
//! and what has not) are a public contract, even if the built-in order changes.

use super::router::FluentRouter;
use axum::{
    Router, body::Body, extract::Request, middleware::Next, response::IntoResponse, routing::Route,
};
use http::Request as HttpRequest;
use std::{convert::Infallible, future::Future};
use tower::{Layer, Service};

/// A position in the middleware stack where application layers can be inserted
/// with [`FluentRouter::with_middleware_at`].
///
/// Listed from innermost (closest to the handler) to outermost. Every slot is
/// inside panic recovery, so a panic in a hook layer becomes a `500`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum MiddlewareSlot {
    /// Innermost, applied as a `route_layer`: authentication has run, so
    /// [`AuthenticatedIdentity`](crate::AuthenticatedIdentity) is in the request
    /// extensions when the caller is authenticated, and the browser login
    /// redirect has already happened. For authorization or tenant checks.
    ///
    /// Like every `route_layer`, it only covers routes added **before**
    /// `setup_middleware()`; it does not cover health probes, public static files,
    /// or the OIDC routes.
    AfterAuth,
    /// The session (if the `session` feature is on) is in the request extensions,
    /// but identity is **not** resolved yet.
    AfterSession,
    /// Outside the session layer: request shaping (deduplication, concurrency and
    /// body-size limits, decompression, path normalization, sensitive-header
    /// marking, API versioning) has run; no session yet.
    BeforeSession,
    /// Inside the `http_request` span created by the logging layer, so events
    /// emitted here carry its fields. CORS and security headers wrap it.
    InsideRequestSpan,
    /// Near the edge: the `x-request-id` is set, the client IP is resolved
    /// ([`ClientIp`](crate::ClientIp)), and the host passed `allowed_hosts`, but
    /// rate limiting, timeouts, and logging have not run. For cheap edge
    /// filtering.
    Edge,
}

impl MiddlewareSlot {
    /// Every slot, innermost first.
    pub const ALL: [MiddlewareSlot; 5] = [
        MiddlewareSlot::AfterAuth,
        MiddlewareSlot::AfterSession,
        MiddlewareSlot::BeforeSession,
        MiddlewareSlot::InsideRequestSpan,
        MiddlewareSlot::Edge,
    ];

    /// `true` for slots applied with `route_layer` rather than `layer`.
    #[must_use]
    pub fn is_route_layer(self) -> bool {
        matches!(self, MiddlewareSlot::AfterAuth)
    }
}

type HookFn<S> = Box<dyn FnOnce(Router<S>) -> Router<S> + Send>;

/// Registered hooks, in registration order.
pub(crate) struct Hooks<S> {
    entries: Vec<(MiddlewareSlot, HookFn<S>)>,
    /// Set once `setup_middleware` has applied the hooks.
    pub(crate) applied: bool,
}

impl<S> Default for Hooks<S> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            applied: false,
        }
    }
}

impl<S> Hooks<S> {
    /// Removes and returns the hooks registered for `slot`, in registration order.
    fn take(&mut self, slot: MiddlewareSlot) -> Vec<HookFn<S>> {
        let (taken, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut self.entries)
            .into_iter()
            .partition(|(s, _)| *s == slot);
        self.entries = kept;
        taken.into_iter().map(|(_, f)| f).collect()
    }
}

impl<State> FluentRouter<State>
where
    State: Clone + Send + Sync + 'static,
{
    /// Inserts `layer` at `slot` when [`setup_middleware`](Self::setup_middleware)
    /// builds the stack.
    ///
    /// Register hooks **before** calling `setup_middleware()`; a hook registered
    /// afterwards is ignored with a warning. Several layers in one slot apply in
    /// registration order: the first registered is the innermost.
    ///
    /// ```rust,no_run
    /// use axum_conf::{Config, FluentRouter, MiddlewareSlot};
    /// use tower_http::set_header::SetResponseHeaderLayer;
    /// use http::{HeaderName, HeaderValue};
    ///
    /// # async fn example() -> axum_conf::Result<()> {
    /// let router = FluentRouter::without_state(Config::new())?
    ///     .with_middleware_at(
    ///         MiddlewareSlot::InsideRequestSpan,
    ///         SetResponseHeaderLayer::overriding(
    ///             HeaderName::from_static("x-served-by"),
    ///             HeaderValue::from_static("app"),
    ///         ),
    ///     )
    ///     .setup_middleware()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn with_middleware_at<L>(mut self, slot: MiddlewareSlot, layer: L) -> Self
    where
        L: Layer<Route> + Clone + Send + Sync + 'static,
        L::Service: Service<HttpRequest<Body>> + Clone + Send + Sync + 'static,
        <L::Service as Service<HttpRequest<Body>>>::Response: IntoResponse + 'static,
        <L::Service as Service<HttpRequest<Body>>>::Error: Into<Infallible> + 'static,
        <L::Service as Service<HttpRequest<Body>>>::Future: Send + 'static,
    {
        if self.hooks.applied {
            tracing::warn!(
                ?slot,
                "with_middleware_at called after setup_middleware(); the layer is ignored. \
                 Register hooks before setup_middleware()."
            );
            return self;
        }
        let hook: HookFn<State> = if slot.is_route_layer() {
            Box::new(move |router: Router<State>| {
                // `route_layer` panics on a router without routes.
                if router.has_routes() {
                    router.route_layer(layer)
                } else {
                    tracing::warn!(
                        ?slot,
                        "no routes were added before setup_middleware(); the hook has nothing \
                         to wrap and is skipped"
                    );
                    router
                }
            })
        } else {
            Box::new(move |router: Router<State>| router.layer(layer))
        };
        self.hooks.entries.push((slot, hook));
        self
    }

    /// Like [`with_middleware_at`](Self::with_middleware_at) for an
    /// `async fn(Request, Next) -> impl IntoResponse` middleware function.
    ///
    /// ```rust,no_run
    /// use axum::{extract::Request, middleware::Next, response::Response};
    /// use axum_conf::{AuthenticatedIdentity, Config, FluentRouter, MiddlewareSlot};
    ///
    /// async fn require_admin(request: Request, next: Next) -> Response {
    ///     // AfterAuth: identity is resolved here.
    ///     let _identity = request.extensions().get::<AuthenticatedIdentity>();
    ///     next.run(request).await
    /// }
    ///
    /// # async fn example() -> axum_conf::Result<()> {
    /// let router = FluentRouter::without_state(Config::new())?
    ///     .with_middleware_fn_at(MiddlewareSlot::AfterAuth, require_admin)
    ///     .setup_middleware()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn with_middleware_fn_at<F, Fut, Out>(self, slot: MiddlewareSlot, f: F) -> Self
    where
        F: FnMut(Request, Next) -> Fut + Clone + Send + Sync + 'static,
        Fut: Future<Output = Out> + Send + 'static,
        Out: IntoResponse + 'static,
    {
        self.with_middleware_at(slot, axum::middleware::from_fn(f))
    }

    /// Applies the hooks registered for `slot` now.
    ///
    /// [`setup_middleware`](Self::setup_middleware) calls this at each slot; call
    /// it yourself only when composing the stack by hand from `setup_*` methods.
    #[must_use]
    pub fn apply_middleware_hooks(mut self, slot: MiddlewareSlot) -> Self {
        for hook in self.hooks.take(slot) {
            self.inner = hook(self.inner);
        }
        self
    }
}
