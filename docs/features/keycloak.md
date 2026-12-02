# Keycloak/OIDC Authentication

The `keycloak` feature adds OpenID Connect (OIDC) authentication with two modes:

- **Bearer-Only (API)**: Validates JWT tokens in `Authorization: Bearer` headers. Best for APIs and service-to-service communication.
- **Authorization Code Flow (Browser)**: Full login/logout flow with session-based identity. Best for web applications with browser users.

Both modes produce a unified `AuthenticatedIdentity` available as an Axum extractor.

## Enable the Feature

```toml
# Cargo.toml
[dependencies]
axum-conf = { version = "0.5", features = ["keycloak"] }
```

## Configuration

### Bearer-Only Mode (API)

```toml
# config/prod.toml
[http.oidc]
issuer_url = "https://keycloak.example.com"
realm = "myrealm"
client_id = "my-service"
client_secret = "{{ OIDC_CLIENT_SECRET }}"
audiences = ["my-service", "account"]
```

Set the secret via environment variable:

```bash
export OIDC_CLIENT_SECRET="your-client-secret"
```

### Authorization Code Flow Mode (Browser)

Adding `redirect_uri` enables the full OIDC login flow with auto-registered routes.

```toml
# config/prod.toml
[http.oidc]
issuer_url = "https://keycloak.example.com"
realm = "myrealm"
client_id = "my-web-app"
client_secret = "{{ OIDC_CLIENT_SECRET }}"
audiences = ["my-web-app"]
redirect_uri = "https://myapp.example.com/auth/callback"
scopes = ["openid"]
post_login_redirect = "/dashboard"
post_logout_redirect = "/"
```

### Provider Compatibility (PingFederate, Entra ID, Auth0, …)

Bearer-token signing keys are resolved via **OIDC discovery**: the library reads
`{issuer}/.well-known/openid-configuration` and fetches the advertised `jwks_uri`,
so any spec-compliant provider works — Keycloak's URL layout is not assumed.

The issuer is derived from `issuer_url` and `realm`:

- `realm` **unset (default)**: issuer = `issuer_url` **verbatim** — set it to the
  provider's exact advertised issuer (byte-exact; discovery validates the match).
  This is the provider-agnostic default.
- `realm` set (Keycloak convention): issuer = `{issuer_url}/realms/{realm}`.

```toml
# PingFederate / any spec-compliant provider: omit realm to use issuer_url verbatim
[http.oidc]
issuer_url = "https://sso.example.com"   # the provider's exact advertised issuer
client_id = "my-app"
client_secret = "{{ OIDC_CLIENT_SECRET }}"
audiences = ["my-app"]
```

If the provider's `/.well-known` endpoint is unreachable from your pods (or you want to
skip the startup discovery roundtrip), set `jwks_url` to fetch keys directly and skip
discovery entirely. Note that this also skips discovery's byte-exact issuer check, so
double-check the derived issuer (logged at `info` level at startup):

```toml
# Explicit JWKS override (skips discovery entirely)
[http.oidc]
issuer_url = "https://sso.example.com"
jwks_url = "https://sso.example.com/pf/JWKS"
client_id = "my-app"
client_secret = "{{ OIDC_CLIENT_SECRET }}"
audiences = ["my-app"]
```

The browser logout route uses the provider's discovered `end_session_endpoint`
(RP-Initiated Logout); when a provider omits it, the Keycloak convention is used as a
fallback if a `realm` is configured, otherwise logout just clears the session locally.

### Corporate / Private CAs

The HTTP client used for OIDC discovery and JWKS fetches trusts the **system CA store in
addition to** the bundled webpki (Mozilla) roots. If your IdP presents a certificate signed
by a corporate CA, either:

- bake the bundle into the image at `/etc/ssl/certs/ca-certificates.crt` (works in
  `FROM scratch` images), or
- point `SSL_CERT_FILE=/path/to/corp-ca.pem` (or `SSL_CERT_DIR`) at it.

When `SSL_CERT_FILE`/`SSL_CERT_DIR` is set it replaces the OS trust store as the *system*
root source; the bundled webpki (Mozilla) roots are still trusted alongside it, so public
IdPs keep working. No configuration inside `[http.oidc]` is needed, and public IdPs keep
working even when the image has no system store at all.

## Using AuthenticatedIdentity

`AuthenticatedIdentity` is the primary extractor for all authentication methods. It works with both Bearer-only and Auth Code Flow modes.

### Required Authentication

Returns 401 if the request is not authenticated:

```rust
use axum::Json;
use axum_conf::AuthenticatedIdentity;
use serde::Serialize;

#[derive(Serialize)]
struct UserInfo {
    user: String,
    email: Option<String>,
    groups: Vec<String>,
}

async fn whoami(identity: AuthenticatedIdentity) -> Json<UserInfo> {
    Json(UserInfo {
        user: identity.user,
        email: identity.email,
        groups: identity.groups,
    })
}
```

### Optional Authentication

Returns `None` for unauthenticated requests instead of 401:

```rust
use axum::Json;
use axum_conf::AuthenticatedIdentity;

async fn greet(identity: Option<AuthenticatedIdentity>) -> String {
    match identity {
        Some(id) => format!(
            "Hello, {}!",
            id.preferred_username.as_deref().unwrap_or(&id.user)
        ),
        None => "Hello, anonymous!".to_string(),
    }
}
```

## Authorization Code Flow

### How It Works

```
  Browser                     Your App                      Keycloak
    │                            │                              │
    │  GET /auth/login           │                              │
    │──────────────────────────▶│                              │
    │                            │  Generate PKCE + CSRF + nonce│
    │                            │  Store in session            │
    │  302 Redirect              │                              │
    │◀──────────────────────────│                              │
    │                            │                              │
    │  GET /realms/.../auth?...  │                              │
    │─────────────────────────────────────────────────────────▶│
    │                            │                              │
    │  User logs in              │                              │
    │◀─────────────────────────────────────────────────────────│
    │                            │                              │
    │  GET /auth/callback?code=…&state=…                       │
    │──────────────────────────▶│                              │
    │                            │  Verify CSRF state           │
    │                            │  Exchange code + PKCE verifier│
    │                            │─────────────────────────────▶│
    │                            │  Access + Refresh + ID tokens│
    │                            │◀─────────────────────────────│
    │                            │  Validate ID token nonce     │
    │                            │  Store tokens in session     │
    │  302 Redirect to /dashboard│                              │
    │◀──────────────────────────│                              │
    │                            │                              │
    │  GET /dashboard            │                              │
    │──────────────────────────▶│                              │
    │                            │  Session → AuthenticatedIdentity
    │  200 OK                    │  (auto-refreshes if expired) │
    │◀──────────────────────────│                              │
    │                            │                              │
    │  GET /auth/logout          │                              │
    │──────────────────────────▶│                              │
    │                            │  Flush session               │
    │  302 Redirect              │  Redirect to Keycloak logout │
    │◀──────────────────────────│─────────────────────────────▶│
```

### Keycloak Client Setup

1. Go to your Keycloak realm → **Clients** → **Create client**
2. Set **Client ID**: `my-web-app`
3. Set **Client type**: OpenID Connect
4. Enable **Client authentication** (makes it a confidential client)
5. Enable **Standard flow** (Authorization Code Flow)
6. Set **Valid redirect URIs**: `https://myapp.example.com/auth/callback`
7. Set **Valid post logout redirect URIs**: `https://myapp.example.com/`
8. Copy the **Client secret** from the Credentials tab

### Complete Working Example

```rust
use axum::{Json, routing::get};
use axum_conf::{AuthenticatedIdentity, Config, FluentRouter, Result};
use serde::Serialize;

#[derive(Serialize)]
struct UserInfo {
    user: String,
    email: Option<String>,
    preferred_username: Option<String>,
    groups: Vec<String>,
}

/// Protected route — requires authentication (401 if not logged in)
async fn dashboard(identity: AuthenticatedIdentity) -> Json<UserInfo> {
    Json(UserInfo {
        user: identity.user,
        email: identity.email,
        preferred_username: identity.preferred_username,
        groups: identity.groups,
    })
}

/// Public route — works with or without authentication
async fn home(identity: Option<AuthenticatedIdentity>) -> String {
    match identity {
        Some(id) => format!("Welcome back, {}!", id.preferred_username.as_deref().unwrap_or(&id.user)),
        None => "Welcome! Please <a href=\"/auth/login\">log in</a>.".to_string(),
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let config = Config::default();
    config.setup_tracing();

    FluentRouter::without_state(config)?
        .route("/", get(home))
        .route("/dashboard", get(dashboard))
        .setup_middleware()
        .await?
        .start()
        .await
}
```

With `config/dev.toml`:

```toml
[http]
bind_port = 3000
max_payload_size_bytes = "1MiB"

[http.oidc]
issuer_url = "https://keycloak.example.com"
realm = "myrealm"
client_id = "my-web-app"
client_secret = "{{ OIDC_CLIENT_SECRET }}"
audiences = ["my-web-app"]
redirect_uri = "http://localhost:3000/auth/callback"
post_login_redirect = "/dashboard"
post_logout_redirect = "/"
```

### Auto-Registered Routes

When `redirect_uri` is set, axum-conf automatically registers these routes:

| Route | Default Path | Purpose |
|-------|-------------|---------|
| Login | `/auth/login` | Redirects to Keycloak authorization endpoint |
| Callback | `/auth/callback` | Handles the authorization code exchange |
| Logout | `/auth/logout` | Clears session and redirects to Keycloak logout (`POST` and `GET`) |

These paths are configurable:

```toml
[http.oidc]
login_route = "/sso/login"
callback_route = "/sso/callback"
logout_route = "/sso/logout"
```

### Sign-out Links and Forms

The login and logout paths are configurable, so UI code should not hard-code them. When the
auth code flow is enabled, `AuthRoutes` is available as an extractor (`Option<AuthRoutes>` if
the flow may be off; the plain extractor responds `404` then):

```rust
use axum_conf::AuthRoutes;

async fn page(routes: AuthRoutes) -> axum::response::Html<String> {
    axum::response::Html(format!(
        r#"<a href="{login}">Sign in</a>
           <form method="post" action="{logout}"><button>Sign out</button></form>"#,
        login = routes.login,
        logout = routes.logout,
    ))
}
```

Prefer a `POST` form for sign-out: a plain `GET` link can be triggered cross-site (for example
by an `<img>` tag), forcing a logout. `GET` is still accepted by default; set
`logout_disable_get = true` once your UI uses the form.

### Security

The auth code flow includes multiple security measures:

- **PKCE (SHA-256)**: Prevents authorization code interception attacks
- **CSRF state parameter**: Validates the callback originated from our login request
- **Nonce validation**: Ensures the ID token was issued for this specific authentication
- **Transparent token refresh**: Expired access tokens are automatically refreshed using the refresh token (with 30-second buffer before expiry)
- **Session-based token storage**: Tokens are stored server-side in the session, never exposed to the browser
- **Session-id rotation at login**: The callback calls `Session::cycle_id()` after the ID token validates and before any token is stored, so a session id planted before login (session fixation) never becomes the authenticated one. Session data carries over and the old id is deleted from the store. If your app has its own login path, call `session.cycle_id().await?` on any privilege change (`axum_conf::Session` is re-exported).

### Bearer + Session Coexistence

When auth code flow is enabled, both Bearer tokens and session cookies work simultaneously:

- **Bearer token takes precedence**: If a request has a valid `Authorization: Bearer` header, it is used regardless of session state
- **Session fallback**: Requests without a Bearer token fall back to session-based identity
- **Passthrough mode**: Unauthenticated requests (no Bearer, no session) pass through without a 401, allowing public routes to work

### Auto-Redirect for Browsers

When `auto_redirect_to_login = true`, unauthenticated browser **page navigations** are
redirected to the login route as `/auth/login?return_to=<original URL>`. The redirect does
**not** create a session; only the login route does, to hold its PKCE verifier, CSRF state,
nonce and the (validated, same-origin) return URL. That session is anonymous and expires after
`session_anonymous_ttl` (default `10m`) unless the login completes, at which point it gets the
full `session_ttl`.

A request is redirected only when all of these hold:

- it is a `GET` or `HEAD` with no `Authorization` header;
- it is a page navigation: `Sec-Fetch-Mode: navigate` with `Sec-Fetch-Dest: document` when the
  browser sends Fetch Metadata, otherwise `Accept` contains `text/html`;
- it is not script-driven (no `datastar-request` or `X-Requested-With` header). Those requests
  get the plain auth response instead of a redirect to an HTML page;
- its path does not end in an asset extension (`redirect_skip_extensions`, by default `js`,
  `css`, `map`, images, fonts, ...).

```toml
[http.oidc]
# ... other OIDC settings ...
redirect_uri = "https://myapp.example.com/auth/callback"
auto_redirect_to_login = true
```

Skip paths (health endpoints, auth routes, static files) are never redirected. API requests (`Accept: application/json`) pass through normally.

```toml
[http]
session_ttl = "1h"             # authenticated sessions (default)
session_anonymous_ttl = "10m"  # login-flow sessions that never completed (default)

[http.oidc]
redirect_skip_extensions = ["js", "css", "png", "ico", "woff2"]  # replaces the default list
```

### OIDC + Basic Auth Coexistence

When auth code flow is enabled (`redirect_uri` set), OIDC and Basic Auth can be used together. This is useful for apps that serve both browser users (OIDC login) and API clients (API keys or Basic Auth).

```toml
[http.oidc]
issuer_url = "https://keycloak.example.com"
realm = "myrealm"
client_id = "my-app"
client_secret = "{{ OIDC_CLIENT_SECRET }}"
audiences = ["my-app"]
redirect_uri = "https://myapp.example.com/auth/callback"
auto_redirect_to_login = true

[http.basic_auth]
mode = "api_key"
[[http.basic_auth.api_keys]]
key = "{{ SERVICE_API_KEY }}"
name = "external-service"
```

How it works:
- Requests with API key/Basic Auth credentials are authenticated by Basic Auth middleware
- Requests with invalid credentials get 401 (never passed through)
- Requests with no credentials pass through to OIDC session/Bearer auth
- Browser requests without any identity are redirected to login (when `auto_redirect_to_login = true`)

> **Note**: In bearer-only mode (no `redirect_uri`), OIDC and Basic Auth remain mutually exclusive since both compete for the `Authorization` header.

## Extracting Keycloak-Specific Claims

For Bearer-only mode, when you need Keycloak-specific claims like realm roles and client roles, use `KeycloakToken`:

```rust
use axum::Json;
use axum_conf::KeycloakToken;
use serde::Serialize;

#[derive(Serialize)]
struct TokenInfo {
    subject: String,
    email: Option<String>,
    realm_roles: Vec<String>,
    client_roles: Vec<String>,
}

async fn token_info(token: KeycloakToken) -> Json<TokenInfo> {
    Json(TokenInfo {
        subject: token.subject().to_string(),
        email: token.email().map(String::from),
        realm_roles: token.realm_roles().iter().map(|r| r.to_string()).collect(),
        client_roles: token.client_roles("my-service")
            .iter()
            .map(|r| r.to_string())
            .collect(),
    })
}
```

> **Note**: `AuthenticatedIdentity` is the recommended extractor for most use cases. Use `KeycloakToken` only when you need Keycloak-specific claims like `client_roles()`.

## Role-Based Access Control

Use the role extractors to gate routes by the roles in `AuthenticatedIdentity`. Roles are extracted from the JWT claim configured via `roles_claim` (default: `applicationRoles`).

```rust
use axum_conf::{role, roles, WithRole, AnyRole};

role!(Admin => "admin");
roles!(EditorOrViewer => "editor", "viewer");

async fn admin_only(admin: WithRole<Admin>) -> String {
    format!("Welcome admin {}!", admin.user)
}

async fn content(user: AnyRole<EditorOrViewer>) -> String {
    format!("Content for {}", user.user)
}
```

See [Role-Based Access Control](role-based-access.md) for the full guide on `WithRole`, `AnyRole`, and `AllRoles` extractors.

## Disabling Authentication for Specific Routes

Use middleware include/exclude to have some routes without auth:

```toml
[http.middleware]
exclude = ["oidc"]  # Disables auth globally - usually not what you want
```

Instead, use public routes before auth middleware:

```rust
use axum::routing::get;
use axum_conf::{Config, FluentRouter, Result};

async fn public_health() -> &'static str { "OK" }
async fn protected_data() -> &'static str { "Secret" }

#[tokio::main]
async fn main() -> Result<()> {
    let config = Config::default();

    FluentRouter::without_state(config)?
        .route("/protected", get(protected_data))
        .setup_middleware()
        .route("/public", get(public_health))
        .await?
        .start()
        .await
}
```

## Configuration Options

| Option | Description | Required | Default |
|--------|-------------|----------|---------|
| `issuer_url` | Base URL of the OIDC provider (the exact advertised issuer when `realm` is unset) | Yes | — |
| `realm` | OIDC realm appended as `/realms/{realm}` (Keycloak); unset uses `issuer_url` verbatim | No | `""` (verbatim) |
| `client_id` | OAuth2 client identifier | Yes | — |
| `client_secret` | OAuth2 client secret | Yes | — |
| `audiences` | Expected JWT audiences (aud claim) | No | `[]` |
| `jwks_url` | Explicit JWKS endpoint; skips OIDC discovery when set | No | — (use discovery) |
| `redirect_uri` | Callback URL; enables auth code flow when set | No | — |
| `scopes` | OAuth2 scopes to request | No | `["openid"]` |
| `post_login_redirect` | Redirect destination after login | No | `"/"` |
| `post_logout_redirect` | Redirect destination after logout | No | `"/"` |
| `login_route` | Login endpoint path | No | `"/auth/login"` |
| `callback_route` | Callback endpoint path | No | `"/auth/callback"` |
| `logout_route` | Logout endpoint path (accepts `POST` and `GET`) | No | `"/auth/logout"` |
| `logout_disable_get` | Reject `GET` on the logout route, leaving `POST` only | No | `false` |
| `auto_redirect_to_login` | Auto-redirect unauthenticated browsers to login | No | `false` |
| `redirect_skip_extensions` | Path extensions never redirected to login | No | assets (`js`, `css`, images, fonts, ...) |

## Error Responses

When authentication fails (Bearer-only mode):

```bash
# Missing token
curl http://localhost:3000/protected
# 401 Unauthorized: {"error":"unauthorized","message":"Missing authorization header"}

# Invalid token
curl -H "Authorization: Bearer invalid" http://localhost:3000/protected
# 401 Unauthorized: {"error":"unauthorized","message":"Invalid token"}

# Expired token
curl -H "Authorization: Bearer $EXPIRED_TOKEN" http://localhost:3000/protected
# 401 Unauthorized: {"error":"unauthorized","message":"Token expired"}
```

## Next Steps

- [Role-Based Access Control](role-based-access.md) - Gate routes by role
- [Sessions](sessions.md) - Session management details
- [PostgreSQL](postgres.md) - Add database support
- [Security Middleware](../middleware/security.md) - Rate limiting, CORS
