//! Authentication middleware: OIDC, Basic Auth, and user span recording.

use super::router::FluentRouter;
use super::user_span;

#[allow(unused_imports)]
use crate::{HttpMiddleware, Result};

#[cfg(feature = "keycloak")]
use std::sync::Arc;

#[cfg(all(feature = "basic-auth", not(feature = "keycloak")))]
use std::sync::Arc;

#[cfg(feature = "basic-auth")]
use super::basic_auth;

impl<State> FluentRouter<State>
where
    State: Clone + Send + Sync + 'static,
{
    /// Sets up OpenID Connect (OIDC) Bearer token authentication.
    ///
    /// Configures JWT token validation using JWKS fetched from the OIDC provider.
    /// Requires the `keycloak` feature to be enabled.
    ///
    /// When `redirect_uri` is configured, uses passthrough mode so that
    /// requests without a Bearer token can be authenticated via session cookies
    /// instead. Without `redirect_uri`, returns 401 for unauthenticated requests.
    ///
    /// # Configuration
    ///
    /// ```toml
    /// [http.oidc]
    /// issuer_url = "https://keycloak.example.com"
    /// realm = "myrealm"
    /// audiences = ["my-client"]
    /// client_id = "my-client"
    /// client_secret = "{{ KEYCLOAK_CLIENT_SECRET }}"
    /// # jwks_url = "https://idp.example.com/pf/JWKS"  # optional: skip discovery
    /// ```
    #[cfg(feature = "keycloak")]
    pub async fn setup_oidc(mut self) -> Result<Self> {
        if let Some(oidc) = &self.config.http.oidc
            && self.is_middleware_enabled(HttpMiddleware::Oidc)
        {
            let issuer = oidc.issuer();

            tracing::trace!(
                realm = %oidc.realm,
                issuer_url = %oidc.issuer_url,
                issuer = %issuer,
                auth_code_flow = oidc.auth_code_flow_enabled(),
                "OIDC middleware enabled"
            );

            let jwks_url = match &oidc.jwks_url {
                // Explicit override: skip discovery entirely. Discovery's byte-exact
                // issuer check is skipped too, so surface the derived issuer — a
                // mismatch (e.g. a stray `realm` on a non-Keycloak provider) would
                // otherwise only show up as runtime 401s.
                Some(url) => {
                    tracing::info!(
                        issuer = %issuer,
                        jwks_url = %url,
                        "OIDC discovery skipped (jwks_url override); Bearer tokens validated against this issuer"
                    );
                    url.clone()
                }
                // Primary: resolve jwks_uri via OIDC discovery (provider-agnostic).
                None => super::oidc_flow::discover_provider_metadata(&issuer, &oidc.realm)
                    .await?
                    .jwks_uri()
                    .to_string(),
            };

            let jwks = super::oidc_bearer::JwksProvider::new(
                jwks_url,
                issuer,
                oidc.audiences.clone(),
                self.config.is_production,
            )
            .await?;

            let bearer_config = Arc::new(super::oidc_bearer::BearerAuthConfig {
                passthrough: oidc.auth_code_flow_enabled(),
                roles_claim: oidc.roles_claim.clone(),
            });

            // Validate Bearer tokens and map to AuthenticatedIdentity (single route_layer)
            self.inner = self
                .inner
                .route_layer(axum::middleware::from_fn(move |request, next| {
                    super::oidc_bearer::bearer_auth_middleware(
                        Arc::clone(&jwks),
                        Arc::clone(&bearer_config),
                        request,
                        next,
                    )
                }));

            // When auth code flow is enabled, add session-to-identity as a layer (runs
            // before route_layers). If a Bearer token is present, the route_layer above
            // will overwrite the session identity, so Bearer takes precedence.
            if oidc.auth_code_flow_enabled() {
                let roles_claim = Arc::new(oidc.roles_claim.clone());
                self.inner = self
                    .inner
                    .layer(axum::middleware::from_fn(move |request, next| {
                        super::oidc_flow::session_to_identity(
                            Arc::clone(&roles_claim),
                            request,
                            next,
                        )
                    }));
            }
        }
        Ok(self)
    }

    /// Sets up OIDC Authorization Code flow routes (login, callback, logout).
    ///
    /// These routes are added as public endpoints (after auth middleware) so they
    /// are accessible without authentication. Only enabled when `redirect_uri`
    /// is configured in `[http.oidc]`.
    ///
    /// This method performs OIDC Discovery to fetch provider metadata.
    #[cfg(feature = "keycloak")]
    pub async fn setup_oidc_routes(mut self) -> Result<Self> {
        if let Some(oidc_config) = &self.config.http.oidc
            && oidc_config.auth_code_flow_enabled()
            && self.is_middleware_enabled(HttpMiddleware::Oidc)
        {
            tracing::trace!(
                login_route = %oidc_config.login_route,
                callback_route = %oidc_config.callback_route,
                logout_route = %oidc_config.logout_route,
                "OIDC auth code flow routes enabled"
            );

            let oidc_client =
                std::sync::Arc::new(super::oidc_flow::OidcClient::discover(oidc_config).await?);

            let login_route = oidc_config.login_route.clone();
            let callback_route = oidc_config.callback_route.clone();
            let logout_route = oidc_config.logout_route.clone();

            // Logout accepts POST (CSRF-safe from a form) and, unless disabled, GET.
            let logout_method_router = if oidc_config.logout_disable_get {
                axum::routing::post(super::oidc_flow::logout_handler)
            } else {
                axum::routing::get(super::oidc_flow::logout_handler)
                    .post(super::oidc_flow::logout_handler)
            };
            let auth_routes = crate::AuthRoutes {
                login: login_route.clone(),
                logout: logout_route.clone(),
            };

            self.inner = self
                .inner
                .route(
                    &login_route,
                    axum::routing::get(super::oidc_flow::login_handler),
                )
                .route(
                    &callback_route,
                    axum::routing::get(super::oidc_flow::callback_handler),
                )
                .route(&logout_route, logout_method_router)
                .layer(axum::Extension(crate::session::SessionTtls {
                    authenticated: self.config.http.session_ttl,
                    anonymous: self.config.http.session_anonymous_ttl,
                }))
                .layer(axum::Extension(auth_routes))
                .layer(axum::Extension(oidc_client));
        }
        Ok(self)
    }

    /// Sets up HTTP Basic Auth and/or API Key authentication.
    ///
    /// When configured, protects all routes (except health endpoints) with authentication.
    /// Supports HTTP Basic Auth (RFC 7617), API Key authentication, or both.
    ///
    /// # Configuration
    ///
    /// ```toml
    /// [http.basic_auth]
    /// mode = "either"  # "basic", "api_key", or "either"
    /// api_key_header = "X-API-Key"
    ///
    /// [[http.basic_auth.users]]
    /// username = "admin"
    /// password = "{{ ADMIN_PASSWORD }}"
    ///
    /// [[http.basic_auth.api_keys]]
    /// key = "{{ API_KEY }}"
    /// name = "service-a"
    /// ```
    ///
    /// # Extracting Identity in Handlers
    ///
    /// ```rust,ignore
    /// use axum::Extension;
    /// use axum_conf::AuthenticatedIdentity;
    ///
    /// async fn handler(Extension(identity): Extension<AuthenticatedIdentity>) -> String {
    ///     format!("Hello, {}!", identity.name)
    /// }
    /// ```
    #[cfg(feature = "basic-auth")]
    pub fn setup_basic_auth(mut self) -> Result<Self> {
        if let Some(basic_auth_config) = &self.config.http.basic_auth
            && self.is_middleware_enabled(HttpMiddleware::BasicAuth)
        {
            // When OIDC auth code flow is also configured, Basic Auth passes through
            // requests with no credentials so OIDC session auth can handle them.
            #[cfg(feature = "keycloak")]
            let passthrough = self
                .config
                .http
                .oidc
                .as_ref()
                .is_some_and(|o| o.auth_code_flow_enabled());
            #[cfg(not(feature = "keycloak"))]
            let passthrough = false;

            tracing::trace!(
                mode = ?basic_auth_config.mode,
                passthrough,
                "BasicAuth middleware enabled"
            );
            let config = Arc::new(basic_auth_config.clone());

            self.inner = self
                .inner
                .route_layer(axum::middleware::from_fn(move |request, next| {
                    let config = Arc::clone(&config);
                    basic_auth::basic_auth_middleware(config, passthrough, request, next)
                }));
        }
        Ok(self)
    }

    /// Wraps the routes built by `routes` in their own, independent Basic Auth
    /// `route_layer` and merges them into the router — independent of whatever
    /// `[http.basic_auth]` / `[http.oidc]` govern the rest of the app.
    ///
    /// This lets a subset of routes require Basic Auth while the rest of the
    /// application uses a different (or no) authentication method — for example,
    /// securing the Prometheus `/metrics` endpoint with a scrape credential while
    /// the rest of the app enforces OIDC bearer tokens (see
    /// [`FluentRouter::setup_metrics`](super::FluentRouter::setup_metrics), which
    /// uses this method internally when `[http.metrics_basic_auth]` is configured).
    ///
    /// Because the sub-router starts empty, its `route_layer` wraps exactly the
    /// routes the closure adds (`route_layer` only wraps routes already present
    /// when it's called) — nothing else in the app is affected by this group's
    /// auth, and this group is unaffected by any other auth layer in the app.
    /// Credentials are always required here (`passthrough` is not offered) —
    /// unlike [`setup_basic_auth`](Self::setup_basic_auth)'s app-wide passthrough
    /// mode, a secured group's auth is never optional or credential-sniffed.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # use axum_conf::{Config, FluentRouter, HttpBasicAuthConfig, Result};
    /// # use axum::routing::get;
    /// # async fn handler() -> &'static str { "secret" }
    /// # async fn example(admin_basic_auth: HttpBasicAuthConfig) -> Result<()> {
    /// let router = FluentRouter::without_state(Config::<()>::default())?
    ///     .secure_with_basic_auth(&admin_basic_auth, |r| r.route("/admin/debug", get(handler)))
    ///     .setup_middleware()
    ///     .await?; // every other route still goes through the app's own auth config
    /// # Ok(())
    /// # }
    /// ```
    #[cfg(feature = "basic-auth")]
    #[must_use]
    pub fn secure_with_basic_auth<F>(
        mut self,
        config: &crate::HttpBasicAuthConfig,
        routes: F,
    ) -> Self
    where
        F: FnOnce(axum::Router<State>) -> axum::Router<State>,
    {
        let secured = with_basic_auth(routes(axum::Router::new()), config);
        self.inner = self.inner.merge(secured);
        self
    }

    /// Sets up Proxy OIDC authentication.
    ///
    /// When configured, reads identity from HTTP headers set by an authenticating
    /// reverse proxy (e.g., oauth2-proxy with Nginx `auth_request`).
    ///
    /// If the user header is absent from a request, it passes through without
    /// setting an identity (no 401 error).
    ///
    /// # Configuration
    ///
    /// ```toml
    /// [http.proxy_oidc]
    /// user_header = "X-Auth-Request-User"
    /// email_header = "X-Auth-Request-Email"
    /// groups_header = "X-Auth-Request-Groups"
    /// preferred_username_header = "X-Auth-Request-Preferred-Username"
    /// access_token_header = "X-Auth-Request-Access-Token"
    /// ```
    #[must_use]
    pub fn setup_proxy_oidc(mut self) -> Self {
        if let Some(proxy_oidc_config) = &self.config.http.proxy_oidc
            && self.is_middleware_enabled(HttpMiddleware::ProxyOidc)
        {
            let is_production = self.config.is_production;

            // `trusted_proxies` matches the direct TCP peer, which is the load
            // balancer (not the proxy) behind a k8s Service / cloud LB. Warn when
            // it's the only anchor so an operator isn't silently deny-all or
            // relying on a spoofable LB-CIDR allow-list; steer them to shared_secret.
            if !proxy_oidc_config.trusted_proxies.is_empty()
                && proxy_oidc_config.effective_shared_secret().is_none()
            {
                tracing::warn!(
                    "Proxy OIDC trusts headers by peer IP (trusted_proxies), which matches the \
                     direct TCP peer. If a load balancer or ingress sits in front of this app, \
                     the peer is the load balancer, not the proxy — prefer [http.proxy_oidc] \
                     shared_secret for load-balanced deployments."
                );
            }

            // Warn loudly at startup about the trust posture rather than per
            // request: identity/role headers are spoofable unless a trust anchor
            // ties them to the real proxy.
            if !proxy_oidc_config.has_trust_anchor() {
                if is_production {
                    tracing::warn!(
                        "Proxy OIDC is enabled in production with no trusted_proxies or \
                         shared_secret configured: X-Auth-Request-* identity headers will be \
                         IGNORED (fail-closed). Configure [http.proxy_oidc] trusted_proxies or \
                         shared_secret to authenticate via the proxy, and set \
                         require_trust_anchor = true to refuse this at startup (the default in \
                         0.10; running without a trust anchor is deprecated)."
                    );
                } else {
                    tracing::warn!(
                        "Proxy OIDC is enabled with no trusted_proxies or shared_secret \
                         configured: X-Auth-Request-* headers are trusted from ANY client. This \
                         is NOT safe for production — configure a trust anchor and set \
                         require_trust_anchor = true to refuse this at startup (the default in \
                         0.10; running without a trust anchor is deprecated)."
                    );
                }
            }

            tracing::trace!("ProxyOidc middleware enabled");
            let config = std::sync::Arc::new(proxy_oidc_config.clone());

            self.inner = self
                .inner
                .route_layer(axum::middleware::from_fn(move |request, next| {
                    let config = std::sync::Arc::clone(&config);
                    super::proxy_oidc::proxy_oidc_middleware(config, is_production, request, next)
                }));
        }
        self
    }

    /// Sets up browser login redirect middleware.
    ///
    /// When OIDC auth code flow is enabled with `auto_redirect_to_login = true`,
    /// unauthenticated browser requests (Accept: text/html) are redirected to the
    /// login route. The original URL is stored in the session for post-login redirect.
    ///
    /// This must be added as the innermost route_layer (before OIDC and BasicAuth)
    /// so it runs AFTER all authentication middleware has resolved identity.
    #[cfg(feature = "keycloak")]
    #[must_use]
    pub fn setup_browser_login_redirect(mut self) -> Self {
        if let Some(oidc) = &self.config.http.oidc
            && oidc.auth_code_flow_enabled()
            && oidc.auto_redirect_to_login
            && self.is_middleware_enabled(HttpMiddleware::Oidc)
        {
            tracing::trace!(
                login_route = %oidc.login_route,
                "Browser login redirect middleware enabled"
            );

            // Build skip paths: auth routes + health/metrics
            let mut skip_paths = vec![
                oidc.login_route.clone(),
                oidc.callback_route.clone(),
                oidc.logout_route.clone(),
                self.config.http.liveness_route.clone(),
                self.config.http.readiness_route.clone(),
            ];
            // The metrics route is only on this router when it has no listener of its own.
            if self.config.http.metrics_bind_addr.is_none() {
                skip_paths.push(self.config.http.metrics_route.clone());
            }

            // Also skip static file paths
            for dir in &self.config.http.directories {
                if let crate::StaticDirRoute::Route(path) = &dir.route {
                    skip_paths.push(path.clone());
                }
            }

            let config = std::sync::Arc::new(super::browser_redirect::BrowserRedirectConfig {
                login_route: oidc.login_route.clone(),
                skip_paths,
                skip_extensions: oidc.effective_redirect_skip_extensions(),
            });

            self.inner = self
                .inner
                .route_layer(axum::middleware::from_fn(move |request, next| {
                    let config = std::sync::Arc::clone(&config);
                    super::browser_redirect::browser_redirect_middleware(config, request, next)
                }));
        }
        self
    }

    /// Records the authenticated username to the logging span.
    ///
    /// This middleware runs after authentication and records the username
    /// to the `user` field of the current tracing span. This ensures all
    /// subsequent logs within the request include the authenticated user.
    ///
    /// Works with all authentication methods (OIDC, Basic Auth, Proxy OIDC)
    /// via `AuthenticatedIdentity`.
    ///
    /// For unauthenticated requests (e.g., health endpoints), the `user`
    /// field remains empty and won't appear in log output.
    ///
    /// This is a `route_layer`: when composing the stack by hand, call it
    /// **before** the authentication `setup_*` methods (so it is inner to them),
    /// and it covers only routes added before it.
    #[must_use]
    pub fn setup_user_span(mut self) -> Self {
        // `route_layer` panics on a router without routes; nothing to record then.
        if !self.inner.has_routes() {
            return self;
        }
        tracing::trace!("UserSpan middleware enabled");
        // A `route_layer` added before the authentication `route_layer`s is
        // inner to all of them, so it runs after every method has resolved the
        // identity. (Before 0.9 this was a plain `layer` added after them, which
        // ran first and never saw a Basic Auth, bearer, or proxy identity.)
        self.inner = self
            .inner
            .route_layer(axum::middleware::from_fn(user_span::record_user_to_span));
        self
    }
}

/// Wraps every route of `router` in its own Basic Auth `route_layer`.
#[cfg(feature = "basic-auth")]
pub(crate) fn with_basic_auth<S>(
    router: axum::Router<S>,
    config: &crate::HttpBasicAuthConfig,
) -> axum::Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    let auth_config = Arc::new(config.clone());
    router.route_layer(axum::middleware::from_fn(move |request, next| {
        basic_auth::basic_auth_middleware(Arc::clone(&auth_config), false, request, next)
    }))
}
