//! Replacing the session layer that
//! [`setup_session_handling`](FluentRouter::setup_session_handling) installs.
//!
//! By default the session layer is built from `[http.session_store]` and the
//! `session_*` cookie settings. An application can register its own store
//! ([`FluentRouter::with_session_store`]) or a fully configured
//! `SessionManagerLayer` ([`FluentRouter::with_session_layer`]) instead. Either
//! way the replacement is applied at the session position of the stack, so the
//! auth layers, the OIDC routes and the `AfterSession` hooks still see the
//! [`Session`](tower_sessions::Session) in the request extensions.

use super::router::FluentRouter;
use tower_sessions::{SessionManagerLayer, SessionStore, service::CookieController};

type InstallFn<S> = Box<dyn FnOnce(FluentRouter<S>) -> FluentRouter<S> + Send>;

/// The session layer the application registered in place of the configured one.
pub(crate) struct SessionSetup<S> {
    /// Installs the replacement; `None` means "build it from the config".
    pub(crate) custom: Option<InstallFn<S>>,
    /// Set once `setup_session_handling` has run.
    pub(crate) applied: bool,
}

impl<S> Default for SessionSetup<S> {
    fn default() -> Self {
        Self {
            custom: None,
            applied: false,
        }
    }
}

impl<State> FluentRouter<State>
where
    State: Clone + Send + Sync + 'static,
{
    /// Uses `store` for sessions instead of the backend selected by
    /// [`SessionStoreConfig`](crate::SessionStoreConfig).
    ///
    /// Use this for backends the library does not provide built-in (e.g. a
    /// Moka, DynamoDB, or custom store). Cookie attributes still come from the
    /// `session_*` config fields. To control the cookie as well, use
    /// [`with_session_layer`](Self::with_session_layer).
    ///
    /// The store is installed by
    /// [`setup_session_handling`](Self::setup_session_handling) (called by
    /// [`setup_middleware`](Self::setup_middleware)), at the session position of
    /// the stack. Register it **before** that; a store registered afterwards is
    /// ignored with a warning. If `session` is excluded in `[http.middleware]`,
    /// no session layer is installed and the store is ignored.
    ///
    /// # Integrity
    ///
    /// Records persisted by a caller-supplied store are **not** HMAC-tagged by
    /// this library (unlike the built-in Postgres/Redis stores). If your store
    /// persists records outside the process, you are responsible for their
    /// integrity — see the security note on [`Self::setup_session_handling`].
    ///
    /// ```rust,no_run
    /// use axum_conf::{Config, FluentRouter};
    /// use tower_sessions::MemoryStore;
    ///
    /// # async fn example() -> axum_conf::Result<()> {
    /// let router = FluentRouter::without_state(Config::new())?
    ///     .with_session_store(MemoryStore::default())
    ///     .setup_middleware()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn with_session_store<St>(self, store: St) -> Self
    where
        St: SessionStore + Clone,
    {
        self.register_session(Box::new(move |router: FluentRouter<State>| {
            router.apply_session_layer(store)
        }))
    }

    /// Uses `layer` as the session layer, as given, instead of building one from
    /// the `session_*` config fields.
    ///
    /// Use this to control what the config does not cover: the cookie name,
    /// domain or path, the expiry policy, signed or private cookies. The layer is
    /// a `tower_sessions` [`SessionManagerLayer`], so the OIDC login flow and
    /// everything else that reads the [`Session`](tower_sessions::Session) keeps
    /// working. For a session system that is not built on `tower_sessions`,
    /// exclude `session` in `[http.middleware]` and register its layer with
    /// [`with_middleware_at`](Self::with_middleware_at) at
    /// [`MiddlewareSlot::BeforeSession`](crate::MiddlewareSlot::BeforeSession).
    ///
    /// The layer is installed by
    /// [`setup_session_handling`](Self::setup_session_handling) (called by
    /// [`setup_middleware`](Self::setup_middleware)), at the session position of
    /// the stack. Register it **before** that; a layer registered afterwards is
    /// ignored with a warning. If `session` is excluded in `[http.middleware]`,
    /// no session layer is installed and this one is ignored.
    ///
    /// The `session_secure_cookie`, `session_same_site` and `session_ttl` settings
    /// do not apply to this layer. The per-session expiry set by the OIDC login
    /// flow (`session_ttl` once logged in, `session_anonymous_ttl` before) still
    /// does, as it is set on the session itself.
    ///
    /// ```rust,no_run
    /// use axum_conf::{Config, FluentRouter};
    /// use tower_sessions::{Expiry, MemoryStore, SessionManagerLayer, cookie::time::Duration};
    ///
    /// # async fn example() -> axum_conf::Result<()> {
    /// let sessions = SessionManagerLayer::new(MemoryStore::default())
    ///     .with_name("app_session")
    ///     .with_domain("example.com")
    ///     .with_expiry(Expiry::OnInactivity(Duration::hours(8)));
    ///
    /// let router = FluentRouter::without_state(Config::new())?
    ///     .with_session_layer(sessions)
    ///     .setup_middleware()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn with_session_layer<St, C>(self, layer: SessionManagerLayer<St, C>) -> Self
    where
        St: SessionStore + Clone,
        C: CookieController + Sync,
    {
        self.register_session(Box::new(move |mut router: FluentRouter<State>| {
            router.inner = router.inner.layer(layer);
            tracing::trace!("Session middleware enabled (application-supplied layer)");
            router
        }))
    }

    /// Warns when a store or layer was registered but never installed.
    ///
    /// `setup_session_handling` takes the registered installer, so
    /// `custom.is_some() && !applied` means it never ran and the application
    /// would serve without a session layer. Every accessor that consumes the
    /// router (`into_inner`, `start`) must call this; a new one must too.
    pub(crate) fn warn_if_session_unapplied(&self) {
        if self.session.custom.is_some() && !self.session.applied {
            tracing::warn!(
                "with_session_store / with_session_layer was called but setup_session_handling() \
                 never ran: the application runs WITHOUT a session layer. Call setup_middleware() \
                 or setup_session_handling() before into_inner()/start()."
            );
        }
    }

    fn register_session(mut self, install: InstallFn<State>) -> Self {
        if self.session.applied {
            tracing::warn!(
                "with_session_store / with_session_layer called after setup_session_handling(); \
                 it is ignored. Register the session store or layer before setup_middleware()."
            );
            return self;
        }
        if self.session.custom.is_some() {
            tracing::warn!(
                "a session store or layer was already registered; the last one registered is used"
            );
        }
        self.session.custom = Some(install);
        self
    }
}
