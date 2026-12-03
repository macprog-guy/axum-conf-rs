//! OIDC Authorization Code Flow implementation.
//!
//! Enabled when `redirect_uri` is set in `[http.oidc]` configuration. Provides:
//!
//! - **Login handler**: Generates PKCE challenge (SHA-256), CSRF state, and nonce;
//!   stores them in the session; redirects to the OIDC provider's authorization endpoint.
//! - **Callback handler**: Validates CSRF state, exchanges the authorization code with
//!   the PKCE verifier, validates the ID token nonce, and stores access/refresh/ID tokens
//!   in the session.
//! - **Logout handler**: Retrieves the ID token hint, flushes the session, and redirects
//!   to the provider's end-session endpoint (RP-Initiated Logout).
//! - **Session-to-identity middleware**: On each request, converts stored session tokens
//!   into an [`AuthenticatedIdentity`]. Transparently refreshes expired access tokens
//!   using the refresh token (with a 30-second buffer before expiry). Skips if a Bearer
//!   token identity is already present, so Bearer always takes precedence.

use std::sync::Arc;

use axum::{
    Extension,
    extract::Query,
    middleware::Next,
    response::{IntoResponse, Redirect, Response},
};
use openidconnect::{
    AuthenticationFlow, AuthorizationCode, ClientId, ClientSecret, CsrfToken, EndpointMaybeSet,
    EndpointNotSet, EndpointSet, IssuerUrl, Nonce, OAuth2TokenResponse, PkceCodeChallenge,
    PkceCodeVerifier, RedirectUrl, Scope, TokenResponse,
    core::{
        CoreAuthDisplay, CoreAuthPrompt, CoreClaimName, CoreClaimType, CoreClientAuthMethod,
        CoreErrorResponseType, CoreGenderClaim, CoreGrantType, CoreJsonWebKey,
        CoreJweContentEncryptionAlgorithm, CoreJweKeyManagementAlgorithm, CoreResponseMode,
        CoreResponseType, CoreRevocableToken, CoreRevocationErrorResponse,
        CoreSubjectIdentifierType, CoreTokenIntrospectionResponse, CoreTokenResponse,
    },
};
use serde::Deserialize;
use tower_sessions::Session;

use crate::{
    AuthMethod, AuthenticatedIdentity, Error, Result, config::HttpOidcConfig, utils::Sensitive,
};

// Session keys
const SESSION_PKCE_VERIFIER: &str = "oidc_pkce_verifier";
const SESSION_CSRF_STATE: &str = "oidc_csrf_state";
const SESSION_NONCE: &str = "oidc_nonce";
/// Its presence marks the session as authenticated; public as
/// [`crate::session::AUTHENTICATED_SESSION_KEY`].
const SESSION_ACCESS_TOKEN: &str = crate::session::AUTHENTICATED_SESSION_KEY;
const SESSION_REFRESH_TOKEN: &str = "oidc_refresh_token";
const SESSION_ID_TOKEN: &str = "oidc_id_token";
const SESSION_TOKEN_EXPIRY: &str = "oidc_token_expiry";
const SESSION_RETURN_URL: &str = "oidc_return_url";

/// The concrete Client type returned by `from_provider_metadata` + `set_redirect_uri`.
/// Auth URL is `EndpointSet` (always in discovery), Token URL is `EndpointMaybeSet`.
type OidcCoreClient = openidconnect::Client<
    openidconnect::EmptyAdditionalClaims,
    CoreAuthDisplay,
    CoreGenderClaim,
    CoreJweContentEncryptionAlgorithm,
    CoreJsonWebKey,
    CoreAuthPrompt,
    openidconnect::StandardErrorResponse<CoreErrorResponseType>,
    CoreTokenResponse,
    CoreTokenIntrospectionResponse,
    CoreRevocableToken,
    CoreRevocationErrorResponse,
    EndpointSet,
    EndpointNotSet,
    EndpointNotSet,
    EndpointNotSet,
    EndpointMaybeSet,
    EndpointMaybeSet,
>;

/// Wraps the openidconnect Client with application-specific configuration.
#[derive(Clone)]
pub(crate) struct OidcClient {
    client: OidcCoreClient,
    http_client: openidconnect::reqwest::Client,
    scopes: Vec<String>,
    audiences: Vec<String>,
    post_login_redirect: String,
    post_logout_redirect: String,
    end_session_url: Option<String>,
    /// JWKS for re-verifying the signature of a stored ID token on the session
    /// path (defense in depth against a tampered/forged session record).
    id_token_keys: Arc<super::oidc_bearer::JwksProvider>,
}

impl OidcClient {
    /// Performs OIDC Discovery and creates the client.
    pub(crate) async fn discover(config: &HttpOidcConfig) -> Result<Self> {
        let issuer_url = config.issuer();

        let provider_metadata = discover_provider_metadata(&issuer_url, &config.realm).await?;

        // RP-Initiated Logout endpoint: typed discovery value, Keycloak-convention
        // fallback only when a realm is configured (legacy behavior), else none.
        let end_session_url = resolve_end_session_url(
            provider_metadata
                .additional_metadata()
                .end_session_endpoint
                .clone(),
            &issuer_url,
            !config.realm.trim().is_empty(),
        );

        // `from_provider_metadata` consumes `provider_metadata`, so capture the
        // JWKS URI string before that call.
        let jwks_uri = provider_metadata.jwks_uri().to_string();

        // A JWKS view used only to re-verify the signature of stored ID tokens on
        // the session path. The ID token's audience is the client id; production
        // fail-closed-on-empty-audiences doesn't apply (audiences is non-empty).
        let id_token_keys = super::oidc_bearer::JwksProvider::new(
            jwks_uri,
            issuer_url.clone(),
            vec![config.client_id.clone()],
            false,
        )
        .await?;

        let http_client = super::oidc_bearer::build_http_client()?;

        let redirect_uri = config
            .redirect_uri
            .as_deref()
            .ok_or_else(|| Error::config("OIDC redirect_uri is required for auth code flow"))?;

        let client = openidconnect::Client::from_provider_metadata(
            provider_metadata,
            ClientId::new(config.client_id.clone()),
            Some(ClientSecret::new(config.client_secret.0.clone())),
        )
        .set_redirect_uri(
            RedirectUrl::new(redirect_uri.to_string())
                .map_err(|e| Error::config(format!("Invalid OIDC redirect_uri: {e}")))?,
        );

        Ok(Self {
            client,
            http_client,
            scopes: config.scopes.clone(),
            audiences: config.audiences.clone(),
            post_login_redirect: config.post_login_redirect.clone(),
            post_logout_redirect: config.post_logout_redirect.clone(),
            end_session_url,
            id_token_keys,
        })
    }

    /// Re-verify the signature of a stored ID token (see
    /// [`super::oidc_bearer::JwksProvider::verify_signature`]).
    async fn verify_id_token_signature(
        &self,
        id_token_jwt: &str,
    ) -> super::oidc_bearer::SignatureCheck {
        self.id_token_keys.verify_signature(id_token_jwt).await
    }

    /// Refreshes tokens using a refresh token.
    pub(crate) async fn refresh_tokens(
        &self,
        refresh_token: &str,
    ) -> std::result::Result<RefreshedTokens, RefreshFailure> {
        let refresh_token = openidconnect::RefreshToken::new(refresh_token.to_string());
        let request = self
            .client
            .exchange_refresh_token(&refresh_token)
            .map_err(|e| {
                tracing::debug!(error = %e, reason = "not_configured", "OIDC token refresh failed");
                RefreshFailure::NotConfigured
            })?;
        let response = request
            .request_async(&self.http_client)
            .await
            .map_err(|e| {
                let reason = RefreshFailure::classify(&e);
                tracing::debug!(error = %e, reason = reason.as_label(), "OIDC token refresh failed");
                reason
            })?;

        let access = response.access_token().secret().clone();
        let refresh = response.refresh_token().map(|t| t.secret().clone());
        // Capture a freshly-issued ID token (when the provider returns one) so the
        // session's stored ID token stays valid and its signature/exp can be
        // re-verified on subsequent requests.
        let id_token = response.id_token().map(ToString::to_string);
        let expiry = response.expires_in().map_or_else(
            // Some providers omit `expires_in` on refresh. Fall back to a short,
            // sane lifetime rather than `0`, which would read as "already
            // expired" and force a refresh on every single request.
            || now_epoch_secs() + DEFAULT_TOKEN_LIFETIME_SECS,
            |d| now_epoch_secs() + d.as_secs(),
        );

        Ok(RefreshedTokens {
            access,
            refresh,
            id_token,
            expiry,
        })
    }
}

/// Why a token refresh failed; a closed set so metric labels stay bounded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RefreshFailure {
    /// The token endpoint answered `invalid_grant` (refresh token expired/revoked).
    InvalidGrant,
    /// Any other OAuth error, unparseable response, or unexpected status.
    IdpError,
    /// The IdP could not be reached (connect, TLS, timeout).
    Transport,
    /// The provider has no token endpoint.
    NotConfigured,
}

impl RefreshFailure {
    /// The `reason` label value.
    pub(crate) fn as_label(self) -> &'static str {
        match self {
            Self::InvalidGrant => "invalid_grant",
            Self::IdpError => "idp_error",
            Self::Transport => "transport",
            Self::NotConfigured => "not_configured",
        }
    }

    /// Classify a token-endpoint error.
    fn classify<RE>(
        e: &openidconnect::RequestTokenError<
            RE,
            openidconnect::StandardErrorResponse<CoreErrorResponseType>,
        >,
    ) -> Self
    where
        RE: std::error::Error + 'static,
    {
        use openidconnect::RequestTokenError as E;
        match e {
            E::ServerResponse(r) if matches!(r.error(), CoreErrorResponseType::InvalidGrant) => {
                Self::InvalidGrant
            }
            E::ServerResponse(_) | E::Parse(..) | E::Other(_) => Self::IdpError,
            E::Request(_) => Self::Transport,
        }
    }
}

/// Recorders for the refresh counters. No-ops without the `metrics` feature so
/// call sites need no cfg noise.
#[cfg(feature = "metrics")]
mod refresh_metrics {
    pub(crate) const REFRESH_FAILURES: &str = "axum_conf_oidc_refresh_failures_total";
    pub(crate) const REFRESH_SUCCESS: &str = "axum_conf_oidc_refresh_success_total";

    pub(crate) fn describe_refresh_metrics() {
        metrics::describe_counter!(
            REFRESH_FAILURES,
            "OIDC session token refresh failures, by reason"
        );
        metrics::describe_counter!(REFRESH_SUCCESS, "Successful OIDC session token refreshes");
        // Register the series at zero so HELP/TYPE render before the first event.
        metrics::counter!(REFRESH_SUCCESS).absolute(0);
        for reason in [
            "invalid_grant",
            "idp_error",
            "transport",
            "not_configured",
            "no_refresh_token",
            "id_token_invalid",
        ] {
            metrics::counter!(REFRESH_FAILURES, "reason" => reason).absolute(0);
        }
    }

    pub(crate) fn record_refresh_failure(reason: &'static str) {
        metrics::counter!(REFRESH_FAILURES, "reason" => reason).increment(1);
    }

    pub(crate) fn record_refresh_success() {
        metrics::counter!(REFRESH_SUCCESS).increment(1);
    }
}

#[cfg(not(feature = "metrics"))]
mod refresh_metrics {
    pub(crate) fn record_refresh_failure(_reason: &'static str) {}
    pub(crate) fn record_refresh_success() {}
}

#[cfg(feature = "metrics")]
pub(crate) use refresh_metrics::describe_refresh_metrics;
use refresh_metrics::{record_refresh_failure, record_refresh_success};

/// Fallback access-token lifetime (seconds) used when a refresh response omits
/// `expires_in`.
const DEFAULT_TOKEN_LIFETIME_SECS: u64 = 300;

/// Tokens returned by [`OidcClient::refresh_tokens`].
pub(crate) struct RefreshedTokens {
    pub access: String,
    pub refresh: Option<String>,
    pub id_token: Option<String>,
    pub expiry: u64,
}

// ---------------------------------------------------------------------------
// Discovery infrastructure (provider metadata, error mapping, end-session URL)
// ---------------------------------------------------------------------------

/// Discovery metadata extension: `end_session_endpoint` (RP-Initiated Logout).
/// Most providers advertise it, but openidconnect's `CoreProviderMetadata`
/// has no typed field for it.
#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
pub(crate) struct EndSessionProviderMetadata {
    end_session_endpoint: Option<String>,
}
impl openidconnect::AdditionalProviderMetadata for EndSessionProviderMetadata {}

/// `CoreProviderMetadata` with the `end_session_endpoint` extension.
/// (Type parameters mirror openidconnect 4.0.1's `CoreProviderMetadata` alias.)
pub(crate) type DiscoveredProviderMetadata = openidconnect::ProviderMetadata<
    EndSessionProviderMetadata,
    CoreAuthDisplay,
    CoreClientAuthMethod,
    CoreClaimName,
    CoreClaimType,
    CoreGrantType,
    CoreJweContentEncryptionAlgorithm,
    CoreJweKeyManagementAlgorithm,
    CoreJsonWebKey,
    CoreResponseMode,
    CoreResponseType,
    CoreSubjectIdentifierType,
>;

/// Classify discovery failures for retry: transport errors and 5xx are
/// transient (`io`, retried); 4xx / parse / validation failures are
/// deterministic misconfiguration (`config`, fail fast). Mirrors
/// `JwksProvider::fetch_jwks` classification.
fn map_discovery_error<RE>(e: openidconnect::DiscoveryError<RE>) -> Error
where
    RE: std::error::Error + 'static,
{
    match &e {
        openidconnect::DiscoveryError::Request(_) => {
            Error::io(format!("OIDC discovery failed: {e}"))
        }
        openidconnect::DiscoveryError::Response(status, _, _) if status.is_server_error() => {
            Error::io(format!("OIDC discovery failed: {e}"))
        }
        _ => Error::config(format!("OIDC discovery failed: {e}")),
    }
}

/// Resolve the RP-Initiated Logout endpoint: discovered value first, then the
/// Keycloak convention (only when a realm is configured), else none.
fn resolve_end_session_url(
    discovered: Option<String>,
    issuer: &str,
    realm_configured: bool,
) -> Option<String> {
    discovered
        .or_else(|| realm_configured.then(|| format!("{issuer}/protocol/openid-connect/logout")))
}

/// Fetch provider metadata from `{issuer}/.well-known/openid-configuration`,
/// retrying transient failures with the standard policy (same envelope as the
/// startup JWKS fetch).
///
/// `realm` is the configured realm (empty when unset). When discovery fails and
/// a realm *is* configured, the error gains an actionable hint — this is the
/// failure a non-Keycloak consumer hits during migration, where the realm-shaped
/// issuer is the likely culprit.
pub(crate) async fn discover_provider_metadata(
    issuer: &str,
    realm: &str,
) -> Result<DiscoveredProviderMetadata> {
    let issuer_url = IssuerUrl::new(issuer.to_string())
        .map_err(|e| Error::config(format!("Invalid OIDC issuer URL: {e}")))?;
    let http_client = super::oidc_bearer::build_http_client()?;
    crate::resilience::retry_transient(crate::resilience::RetryPolicy::default(), || {
        let issuer_url = issuer_url.clone();
        let http_client = &http_client;
        async move {
            DiscoveredProviderMetadata::discover_async(issuer_url, http_client)
                .await
                .map_err(map_discovery_error)
        }
    })
    .await
    .map_err(|e| with_realm_hint(e, issuer, realm))
}

/// Append an actionable hint to a discovery error when a `realm` is configured,
/// preserving the original error kind (so retry/fail-fast classification is
/// unchanged). Non-Keycloak providers that mistakenly inherit a realm resolve to
/// a `/realms/{realm}` issuer that 404s at discovery; this tells them to unset it.
fn with_realm_hint(err: Error, issuer: &str, realm: &str) -> Error {
    if realm.trim().is_empty() {
        return err;
    }
    Error::new(
        err.kind(),
        format!(
            "{err}; issuer resolved to `{issuer}`; if your provider is not Keycloak, unset `realm`"
        ),
    )
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

/// Query parameters of the login route.
#[derive(Deserialize)]
pub(crate) struct LoginParams {
    /// Where to return after login (set by the browser redirect). Only a
    /// same-origin relative path is honoured.
    return_to: Option<String>,
}

/// GET /auth/login — redirects to the OIDC provider's authorization endpoint.
///
/// This is the only place the login flow creates a session (to hold the PKCE
/// verifier, CSRF state, nonce and return URL). It is anonymous, so it gets the
/// short `session_anonymous_ttl`.
pub(crate) async fn login_handler(
    session: Session,
    Query(params): Query<LoginParams>,
    Extension(oidc): Extension<Arc<OidcClient>>,
    Extension(ttls): Extension<crate::session::SessionTtls>,
) -> impl IntoResponse {
    let (pkce_challenge, pkce_verifier) = PkceCodeChallenge::new_random_sha256();

    let mut auth_request = oidc.client.authorize_url(
        AuthenticationFlow::<CoreResponseType>::AuthorizationCode,
        CsrfToken::new_random,
        Nonce::new_random,
    );

    for scope in &oidc.scopes {
        auth_request = auth_request.add_scope(Scope::new(scope.clone()));
    }

    let (auth_url, csrf_state, nonce) = auth_request.set_pkce_challenge(pkce_challenge).url();

    // Store flow state in session
    let _ = session
        .insert(SESSION_PKCE_VERIFIER, pkce_verifier.secret().clone())
        .await;
    let _ = session
        .insert(SESSION_CSRF_STATE, csrf_state.secret().clone())
        .await;
    let _ = session.insert(SESSION_NONCE, nonce.secret().clone()).await;

    // Return URL from the browser redirect: validated before it is stored, and
    // again before it is used in the callback.
    match params
        .return_to
        .filter(|url| crate::utils::is_safe_local_path(url))
    {
        Some(return_to) => {
            let _ = session.insert(SESSION_RETURN_URL, return_to).await;
        }
        None => {
            let _ = session.remove::<String>(SESSION_RETURN_URL).await;
        }
    }

    // A session that is not yet authenticated gets the short anonymous expiry.
    if !crate::session::is_session_authenticated(&session).await {
        ttls.mark_anonymous(&session);
    }

    Redirect::temporary(auth_url.as_str())
}

#[derive(Deserialize)]
pub(crate) struct CallbackParams {
    code: String,
    state: String,
}

/// GET /auth/callback — exchanges the authorization code for tokens.
pub(crate) async fn callback_handler(
    session: Session,
    Query(params): Query<CallbackParams>,
    Extension(oidc): Extension<Arc<OidcClient>>,
    Extension(ttls): Extension<crate::session::SessionTtls>,
) -> std::result::Result<impl IntoResponse, Error> {
    // Verify CSRF state
    let stored_state: String = session
        .get(SESSION_CSRF_STATE)
        .await
        .map_err(|e| Error::authentication(format!("Session error: {e}")))?
        .ok_or_else(|| Error::authentication("Missing CSRF state in session"))?;

    if params.state != stored_state {
        return Err(Error::authentication("CSRF state mismatch"));
    }

    // Retrieve PKCE verifier and nonce
    let pkce_verifier_secret: String = session
        .get(SESSION_PKCE_VERIFIER)
        .await
        .map_err(|e| Error::authentication(format!("Session error: {e}")))?
        .ok_or_else(|| Error::authentication("Missing PKCE verifier in session"))?;

    let nonce_secret: String = session
        .get(SESSION_NONCE)
        .await
        .map_err(|e| Error::authentication(format!("Session error: {e}")))?
        .ok_or_else(|| Error::authentication("Missing nonce in session"))?;

    // Exchange code for tokens
    let token_response = oidc
        .client
        .exchange_code(AuthorizationCode::new(params.code))
        .map_err(|e| Error::authentication(format!("Token endpoint not configured: {e}")))?
        .set_pkce_verifier(PkceCodeVerifier::new(pkce_verifier_secret))
        .request_async(&oidc.http_client)
        .await
        .map_err(|e| Error::authentication(format!("Token exchange failed: {e}")))?;

    // Validate ID token nonce
    let id_token = token_response
        .id_token()
        .ok_or_else(|| Error::authentication("No ID token in response"))?;

    let trusted_audiences = oidc.audiences.clone();
    let verifier = oidc
        .client
        .id_token_verifier()
        .set_other_audience_verifier_fn(move |aud| {
            trusted_audiences.iter().any(|a| a.as_str() == aud.as_str())
        });
    let _claims = id_token
        .claims(&verifier, &Nonce::new(nonce_secret))
        .map_err(|e| Error::authentication(format!("ID token validation failed: {e}")))?;

    // Log the full ID token claims for debugging. Claims are PII, so this is
    // gated behind an explicit opt-in (AXUM_CONF_LOG_TOKEN_CLAIMS), not merely
    // the DEBUG level.
    if super::oidc_bearer::log_token_claims_enabled() && tracing::enabled!(tracing::Level::DEBUG) {
        let jwt_str = id_token.to_string();
        let jwt_parts: Vec<&str> = jwt_str.split('.').collect();
        if jwt_parts.len() == 3 {
            use base64::Engine;
            let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
            if let Ok(payload) = engine.decode(jwt_parts[1])
                && let Ok(raw_claims) = serde_json::from_slice::<serde_json::Value>(&payload)
            {
                tracing::debug!(
                    id_token_claims = %raw_claims,
                    has_refresh_token = token_response.refresh_token().is_some(),
                    expires_in_secs = ?token_response.expires_in().map(|d| d.as_secs()),
                    "auth code flow token response before session storage"
                );
            }
        }
    }

    // Rotate the session id before any credential is stored. The pre-login
    // session id was issued to an unauthenticated visitor (and may have been
    // planted by an attacker), so it must never become the authenticated one
    // (session fixation, OWASP ASVS 3.2.1). Session data carries over; the old
    // id is deleted from the store when the response is written. Failing here
    // aborts the login rather than leaving a fixable session.
    session
        .cycle_id()
        .await
        .map_err(|e| Error::authentication(format!("Session rotation failed: {e}")))?;

    // The session is about to become authenticated: give it the full lifetime.
    ttls.mark_authenticated(&session);

    // Store tokens in session
    let _ = session
        .insert(
            SESSION_ACCESS_TOKEN,
            token_response.access_token().secret().clone(),
        )
        .await;

    if let Some(refresh_token) = token_response.refresh_token() {
        let _ = session
            .insert(SESSION_REFRESH_TOKEN, refresh_token.secret().clone())
            .await;
    }

    // Serialize the ID token as a raw JWT string for later claim parsing
    let _ = session.insert(SESSION_ID_TOKEN, id_token.to_string()).await;

    // Always record an expiry so the access token is eventually refreshed. When
    // the provider omits `expires_in`, fall back to a short lifetime (matching the
    // refresh path) rather than leaving it unset, which would treat the token as
    // never-expiring.
    let expiry = token_response.expires_in().map_or_else(
        || now_epoch_secs() + DEFAULT_TOKEN_LIFETIME_SECS,
        |d| now_epoch_secs() + d.as_secs(),
    );
    let _ = session.insert(SESSION_TOKEN_EXPIRY, expiry).await;

    // Clean up flow state from session
    let _ = session.remove::<String>(SESSION_PKCE_VERIFIER).await;
    let _ = session.remove::<String>(SESSION_CSRF_STATE).await;
    let _ = session.remove::<String>(SESSION_NONCE).await;

    // Use stored return URL (from browser redirect) if available, else fall back to config
    let return_url: Option<String> = session.get(SESSION_RETURN_URL).await.ok().flatten();
    let _ = session.remove::<String>(SESSION_RETURN_URL).await;

    let redirect_target = return_url
        // Only same-origin relative paths; reject protocol-relative (`//host`)
        // and backslash-tricked (`/\host`) open-redirect vectors.
        .filter(|url| crate::utils::is_safe_local_path(url))
        .unwrap_or_else(|| oidc.post_login_redirect.clone());

    Ok(Redirect::temporary(&redirect_target))
}

/// GET /auth/logout — clears the session and redirects.
pub(crate) async fn logout_handler(
    session: Session,
    Extension(oidc): Extension<Arc<OidcClient>>,
) -> impl IntoResponse {
    // Get ID token hint before flushing
    let id_token_hint: Option<String> = session.get(SESSION_ID_TOKEN).await.ok().flatten();

    // Clear the entire session
    let _ = session.flush().await;

    // Redirect to OIDC provider's end-session endpoint if available
    if let Some(end_session_url) = &oidc.end_session_url {
        // Infallible last-resort fallback, parsed once. The `expect` is on a
        // compile-time-constant, valid URL and can never fire.
        #[allow(clippy::expect_used)]
        static FALLBACK_URL: std::sync::LazyLock<url::Url> = std::sync::LazyLock::new(|| {
            url::Url::parse("http://localhost/").expect("a constant, valid URL")
        });
        let mut url = url::Url::parse(end_session_url).unwrap_or_else(|_| {
            url::Url::parse(&oidc.post_logout_redirect).unwrap_or_else(|_| FALLBACK_URL.clone())
        });
        {
            let mut query = url.query_pairs_mut();
            if let Some(id_token) = &id_token_hint {
                query.append_pair("id_token_hint", id_token);
            }
            query.append_pair("post_logout_redirect_uri", &oidc.post_logout_redirect);
        }
        Redirect::temporary(url.as_str())
    } else {
        Redirect::temporary(&oidc.post_logout_redirect)
    }
}

// ---------------------------------------------------------------------------
// Session-to-identity middleware
// ---------------------------------------------------------------------------

/// Middleware that populates `AuthenticatedIdentity` from session tokens.
///
/// Skips if an identity is already set (e.g. from Bearer token validation).
/// Transparently refreshes expired access tokens when a refresh token is available.
pub(crate) async fn session_to_identity(
    roles_claim: std::sync::Arc<String>,
    mut request: axum::extract::Request,
    next: Next,
) -> Response {
    // Skip if identity already set by Bearer token validation
    if AuthenticatedIdentity::present_in(request.extensions()) {
        return next.run(request).await;
    }

    let session = match request.extensions().get::<Session>() {
        Some(s) => s.clone(),
        None => return next.run(request).await,
    };

    let access_token: Option<String> = session.get(SESSION_ACCESS_TOKEN).await.ok().flatten();
    if access_token.is_none() {
        return next.run(request).await;
    }

    // Check expiry and refresh if needed
    let token_expiry: Option<u64> = session.get(SESSION_TOKEN_EXPIRY).await.ok().flatten();
    let now = now_epoch_secs();
    let is_expired = token_expiry
        .map(|exp| now >= exp.saturating_sub(30))
        .unwrap_or(false);

    let mut just_refreshed = false;
    if is_expired {
        let oidc_client = request.extensions().get::<Arc<OidcClient>>().cloned();
        let refresh_token: Option<String> = session.get(SESSION_REFRESH_TOKEN).await.ok().flatten();

        match (oidc_client, refresh_token) {
            (Some(client), Some(refresh)) => {
                match client.refresh_tokens(&refresh).await {
                    Ok(refreshed) => {
                        let _ = session
                            .insert(SESSION_ACCESS_TOKEN, &refreshed.access)
                            .await;
                        if let Some(rt) = &refreshed.refresh {
                            let _ = session.insert(SESSION_REFRESH_TOKEN, rt).await;
                        }
                        // Re-store the freshly-issued ID token (when present) so it
                        // stays valid for signature re-verification below.
                        if let Some(idt) = &refreshed.id_token {
                            let _ = session.insert(SESSION_ID_TOKEN, idt).await;
                        }
                        let _ = session.insert(SESSION_TOKEN_EXPIRY, refreshed.expiry).await;
                        // Success is counted once the new ID token passes
                        // signature re-verification below.
                        just_refreshed = true;
                        // Continue — identity will be built below from the ID token
                    }
                    Err(reason) => {
                        // Refresh failed — clear session
                        record_refresh_failure(reason.as_label());
                        let _ = session.flush().await;
                        return next.run(request).await;
                    }
                }
            }
            _ => {
                // No refresh token or no client — clear and pass through
                record_refresh_failure("no_refresh_token");
                let _ = session.flush().await;
                return next.run(request).await;
            }
        }
    }

    // Build identity from stored ID token claims
    if let Ok(Some(id_token_str)) = session.get::<String>(SESSION_ID_TOKEN).await {
        // Defense in depth: re-verify the stored ID token's signature. The claims
        // were already validated at callback time, but an external session store
        // (Postgres/Redis) could be tampered with — a definitively invalid
        // signature means a forged record, so drop identity and clear the session.
        // `Unverifiable` (transient JWKS issue / missed key rotation) is tolerated
        // because the stored record's integrity is also protected by its HMAC tag.
        if let Some(client) = request.extensions().get::<Arc<OidcClient>>().cloned()
            && matches!(
                client.verify_id_token_signature(&id_token_str).await,
                super::oidc_bearer::SignatureCheck::Invalid
            )
        {
            tracing::warn!(
                "stored session ID token failed signature re-verification; clearing session"
            );
            if just_refreshed {
                record_refresh_failure("id_token_invalid");
            }
            let _ = session.flush().await;
            return next.run(request).await;
        }

        let current_access: Option<String> = session.get(SESSION_ACCESS_TOKEN).await.ok().flatten();
        if let Some(identity) =
            parse_id_token_to_identity(&id_token_str, current_access.as_deref(), &roles_claim)
        {
            request.extensions_mut().insert(Arc::new(identity));
        }
    }

    // Reached only when verification did not reject the refreshed token.
    if just_refreshed {
        record_refresh_success();
    }

    next.run(request).await
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Parses a JWT ID token (without cryptographic verification — it was already
/// verified at callback time) to extract claims for `AuthenticatedIdentity`.
fn parse_id_token_to_identity(
    id_token_jwt: &str,
    access_token: Option<&str>,
    roles_claim: &str,
) -> Option<AuthenticatedIdentity> {
    // JWT format: header.payload.signature — extract the payload (middle segment)
    // without allocating a Vec; require exactly three segments.
    let mut segments = id_token_jwt.split('.');
    let (Some(_header), Some(payload_b64), Some(_sig), None) = (
        segments.next(),
        segments.next(),
        segments.next(),
        segments.next(),
    ) else {
        return None;
    };

    use base64::Engine;
    let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let payload = engine.decode(payload_b64).ok()?;
    let claims: serde_json::Value = serde_json::from_slice(&payload).ok()?;

    if super::oidc_bearer::log_token_claims_enabled() {
        tracing::debug!(
            claim_keys = ?claims.as_object().map(|o| o.keys().collect::<Vec<_>>()),
            has_sub = claims.get("sub").is_some(),
            has_email = claims.get("email").is_some(),
            has_preferred_username = claims.get("preferred_username").is_some(),
            has_realm_access = claims.get("realm_access").is_some(),
            "id token claims shape from session"
        );
    }

    let sub = claims.get("sub")?.as_str()?.to_string();

    let email = claims
        .get("email")
        .and_then(|v| v.as_str())
        .map(String::from);

    let preferred_username = claims
        .get("preferred_username")
        .and_then(|v| v.as_str())
        .map(String::from);

    // Extract groups from realm_access.roles (Keycloak convention)
    let groups = claims
        .get("realm_access")
        .and_then(|ra| ra.get("roles"))
        .and_then(|r| r.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();

    // Extract application roles from the configured top-level claim
    let roles = claims
        .get(roles_claim)
        .and_then(|r| r.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();

    Some(AuthenticatedIdentity {
        method: AuthMethod::Oidc,
        user: sub,
        email,
        groups,
        roles,
        preferred_username,
        access_token: access_token.map(Sensitive::from),
    })
}

fn now_epoch_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;

    /// Helper: encode a JSON claims object as a fake JWT (header.payload.signature).
    fn fake_jwt(claims: &serde_json::Value) -> String {
        let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let header = engine.encode(b"{}");
        let payload = engine.encode(serde_json::to_vec(claims).unwrap());
        let signature = engine.encode(b"sig");
        format!("{header}.{payload}.{signature}")
    }

    #[test]
    fn refresh_failure_classification() {
        use openidconnect::{RequestTokenError as E, StandardErrorResponse as R};
        type Err = E<std::io::Error, R<CoreErrorResponseType>>;
        let resp = |t| -> Err { E::ServerResponse(R::new(t, None, None)) };
        assert_eq!(
            RefreshFailure::classify(&resp(CoreErrorResponseType::InvalidGrant)),
            RefreshFailure::InvalidGrant
        );
        assert_eq!(
            RefreshFailure::classify(&resp(CoreErrorResponseType::InvalidClient)),
            RefreshFailure::IdpError
        );
        let other: Err = E::Other("boom".into());
        assert_eq!(RefreshFailure::classify(&other), RefreshFailure::IdpError);
        let transport: Err = E::Request(std::io::Error::other("down"));
        assert_eq!(
            RefreshFailure::classify(&transport),
            RefreshFailure::Transport
        );
        assert_eq!(RefreshFailure::NotConfigured.as_label(), "not_configured");
    }

    #[cfg(feature = "metrics")]
    #[tokio::test]
    async fn describe_registers_series_at_zero() {
        let m = crate::testing::LocalMetrics::new(&crate::HttpConfig::default());
        describe_refresh_metrics();
        let out = m.render();
        assert!(
            out.contains("# TYPE axum_conf_oidc_refresh_success_total counter"),
            "{out}"
        );
        assert!(
            out.contains("axum_conf_oidc_refresh_success_total 0"),
            "{out}"
        );
    }

    #[cfg(feature = "metrics")]
    #[tokio::test]
    async fn refresh_counters_are_recorded() {
        let m = crate::testing::LocalMetrics::new(&crate::HttpConfig::default());
        describe_refresh_metrics();
        record_refresh_failure("invalid_grant");
        record_refresh_failure("invalid_grant");
        record_refresh_success();
        let out = m.render();
        assert!(
            out.contains("# HELP axum_conf_oidc_refresh_failures_total"),
            "{out}"
        );
        assert!(
            out.contains("# TYPE axum_conf_oidc_refresh_failures_total counter"),
            "{out}"
        );
        assert!(
            out.contains("# TYPE axum_conf_oidc_refresh_success_total counter"),
            "{out}"
        );
        assert!(
            out.contains("axum_conf_oidc_refresh_failures_total{reason=\"invalid_grant\"} 2"),
            "{out}"
        );
        assert!(
            out.contains("axum_conf_oidc_refresh_success_total 1"),
            "{out}"
        );
    }

    #[test]
    fn test_parse_id_token_full_claims() {
        let claims = serde_json::json!({
            "sub": "user-123",
            "email": "user@example.com",
            "preferred_username": "jdoe",
            "realm_access": {
                "roles": ["admin", "user"]
            }
        });
        let jwt = fake_jwt(&claims);

        let identity =
            parse_id_token_to_identity(&jwt, Some("access-tok"), "applicationRoles").unwrap();
        assert_eq!(identity.user, "user-123");
        assert_eq!(identity.email.as_deref(), Some("user@example.com"));
        assert_eq!(identity.preferred_username.as_deref(), Some("jdoe"));
        assert_eq!(identity.groups, vec!["admin", "user"]);
        assert!(matches!(identity.method, AuthMethod::Oidc));
        assert!(identity.access_token.is_some());
    }

    #[test]
    fn test_parse_id_token_minimal_claims() {
        let claims = serde_json::json!({ "sub": "user-456" });
        let jwt = fake_jwt(&claims);

        let identity = parse_id_token_to_identity(&jwt, None, "applicationRoles").unwrap();
        assert_eq!(identity.user, "user-456");
        assert!(identity.email.is_none());
        assert!(identity.preferred_username.is_none());
        assert!(identity.groups.is_empty());
        assert!(identity.access_token.is_none());
    }

    #[test]
    fn test_parse_id_token_missing_sub_returns_none() {
        let claims = serde_json::json!({ "email": "no-sub@example.com" });
        let jwt = fake_jwt(&claims);

        assert!(parse_id_token_to_identity(&jwt, None, "applicationRoles").is_none());
    }

    #[test]
    fn test_parse_id_token_invalid_jwt_format() {
        assert!(parse_id_token_to_identity("not-a-jwt", None, "applicationRoles").is_none());
        assert!(parse_id_token_to_identity("only.two", None, "applicationRoles").is_none());
        assert!(parse_id_token_to_identity("", None, "applicationRoles").is_none());
    }

    #[test]
    fn test_parse_id_token_invalid_base64_payload() {
        assert!(parse_id_token_to_identity("a.!!!invalid.c", None, "applicationRoles").is_none());
    }

    #[test]
    fn test_parse_id_token_invalid_json_payload() {
        let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let header = engine.encode(b"{}");
        let payload = engine.encode(b"not json");
        let sig = engine.encode(b"sig");
        let jwt = format!("{header}.{payload}.{sig}");

        assert!(parse_id_token_to_identity(&jwt, None, "applicationRoles").is_none());
    }

    #[test]
    fn test_parse_id_token_with_empty_roles() {
        let claims = serde_json::json!({
            "sub": "user-789",
            "realm_access": { "roles": [] }
        });
        let jwt = fake_jwt(&claims);

        let identity = parse_id_token_to_identity(&jwt, None, "applicationRoles").unwrap();
        assert!(identity.groups.is_empty());
    }

    #[test]
    fn test_parse_id_token_with_application_roles() {
        let claims = serde_json::json!({
            "sub": "user-roles",
            "applicationRoles": ["editor", "viewer"]
        });
        let jwt = fake_jwt(&claims);

        let identity = parse_id_token_to_identity(&jwt, None, "applicationRoles").unwrap();
        assert_eq!(identity.roles, vec!["editor", "viewer"]);
        assert!(identity.groups.is_empty());
    }

    #[test]
    fn test_parse_id_token_with_custom_roles_claim() {
        let claims = serde_json::json!({
            "sub": "user-custom",
            "myAppRoles": ["admin", "manager"]
        });
        let jwt = fake_jwt(&claims);

        let identity = parse_id_token_to_identity(&jwt, None, "myAppRoles").unwrap();
        assert_eq!(identity.roles, vec!["admin", "manager"]);
    }

    #[test]
    fn test_parse_id_token_roles_default_to_empty() {
        let claims = serde_json::json!({ "sub": "user-no-roles" });
        let jwt = fake_jwt(&claims);

        let identity = parse_id_token_to_identity(&jwt, None, "applicationRoles").unwrap();
        assert!(identity.roles.is_empty());
    }

    #[test]
    fn test_now_epoch_secs_is_reasonable() {
        let now = now_epoch_secs();
        // Should be after 2024-01-01 and before 2100-01-01
        assert!(now > 1_704_067_200);
        assert!(now < 4_102_444_800);
    }

    #[test]
    fn discovery_error_classification() {
        use openidconnect::DiscoveryError;
        let io_err = || std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "refused");

        // Transport failures and 5xx are transient (retried).
        assert!(
            map_discovery_error(DiscoveryError::<std::io::Error>::Request(io_err())).is_transient()
        );
        assert!(
            map_discovery_error(DiscoveryError::<std::io::Error>::Response(
                http::StatusCode::INTERNAL_SERVER_ERROR,
                vec![],
                "server error".into()
            ))
            .is_transient()
        );

        // 4xx and everything else is deterministic misconfiguration (fail fast).
        assert!(
            !map_discovery_error(DiscoveryError::<std::io::Error>::Response(
                http::StatusCode::NOT_FOUND,
                vec![],
                "not found".into()
            ))
            .is_transient()
        );
        assert!(
            !map_discovery_error(DiscoveryError::<std::io::Error>::Other("bad".into()))
                .is_transient()
        );
    }

    #[test]
    fn end_session_url_resolution() {
        // Discovered value wins.
        assert_eq!(
            resolve_end_session_url(Some("https://sso/logout".into()), "https://sso", true),
            Some("https://sso/logout".to_string())
        );
        // Absent + realm configured: Keycloak-convention fallback (current behavior).
        assert_eq!(
            resolve_end_session_url(None, "https://kc/realms/r", true),
            Some("https://kc/realms/r/protocol/openid-connect/logout".to_string())
        );
        // Absent + no realm: no RP-initiated logout (local logout only).
        assert_eq!(resolve_end_session_url(None, "https://sso", false), None);
    }
}
