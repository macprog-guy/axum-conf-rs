# Implementation plan: hardening and extensibility (0.8.5 → 0.9.x)

Status: implemented on branch `feat/0.9-hardening` (one commit per phase; see Implementation notes) · Written 2026-12-02 against `0.8.4` (`2a2cde0`)

This plan covers nine requested changes, grouped into seven phases. Phases are ordered by
risk and dependency. Small security fixes ship first. Shared building blocks (the session
marker, the placeholder lexer, middleware hooks, the client-IP extractor) land before the
features that use them.

| Phase | Theme | Depends on | Breaking? | Target |
| --- | --- | --- | --- | --- |
| 1 | Query string out of the span · export the session marker | — | No | 0.8.5 |
| 2 | Placeholder engine: lexer, comments, fail-on-unset, typed, scan/dry-run API | — | **Yes** (unset vars fail) | 0.9.0 |
| 3 | Strict mode for the flattened config | 2 (shared loader) | No (opt-in) | 0.9.0 |
| 4 | Bounded, short-lived anonymous sessions | 1 | Behavioral (new defaults) | 0.9.0 |
| 5 | Public middleware-position hooks | — | No | 0.9.0 |
| 6 | Metrics: default buckets, separate listener, test helper | 5 (optional) | Behavioral (`/metrics` output) | 0.9.0 |
| 7 | Edge: client-IP extractor → allowed hosts → event-stream shutdown cutoff | 5 | No (opt-in / safe default) | 0.9.x |

Every phase ends with: `make lint`, `cargo test --all-features`, a build with
`--no-default-features --features tower-http-06,production`, a CHANGELOG entry, and docs updates.
Any phase that adds a middleware step also updates `MIDDLEWARE_ORDER` in
`src/fluent/tests/middleware/ordering.rs` and regenerates the CLAUDE.md table, since
`claude_md_table_matches_generated` enforces it.

---

## Phase 1 — Quick security wins (0.8.5, non-breaking)

### 1a. Keep the query string out of the `http_request` span

**Problem.** `setup_logging` (`src/fluent/observability.rs:435`) records `uri = %request.uri()`,
which includes the query. Every event emitted inside the span carries it, including WARN lines,
the OpenTelemetry export, and anything an app logs from a handler. That leaks the OIDC callback's
`?code=…&state=…` and Datastar's `?datastar={signals}`.

**Change.**
- Record the path only: `path = %request.uri().path()`. Keep the field name `uri` so existing
  log queries don't break, but fill it with the path. (Alternative: rename it to `path`. That is
  cleaner but breaks dashboards, so leave the rename to 1.0.)
- Add an opt-in for debugging: `[logging] log_query = "none" | "keys" | "full"`, default `"none"`.
  `"keys"` records `query_keys = "code,state"` with no values, which is useful for spotting
  Datastar or OAuth traffic without leaking anything. `"full"` keeps today's behaviour and logs a
  startup WARN when `is_production`.
- Audit the other places a full URI can reach logs: `browser_redirect.rs:74` (it is persisted
  to the session, not logged, so it's fine), API-versioning query parsing (`features.rs:378`,
  not logged), and the OIDC callback error paths in `oidc_flow.rs`. Check that no error formats
  the full URI.

**Tests** (`src/fluent/tests/middleware/` plus `tracing-test`):
- Send `GET /auth/callback?code=SECRET123&state=S`. Inside the handler, emit
  `tracing::warn!("x")`. Assert that the captured logs contain the path and do not contain
  `SECRET123`.
- The same check for `?datastar=%7B%22token%22…`.
- With `log_query = "keys"`, assert the logs contain `code,state` and no values.

### 1b. Export the authenticated-session marker

**Problem.** `SESSION_ACCESS_TOKEN = "oidc_access_token"` is private (`oidc_flow.rs:48`). Custom
session stores and app code can't tell an anonymous session record from an authenticated one,
and Phase 4 needs that distinction.

**Change.** Add a public module, `axum_conf::session` (feature `keycloak`; the record helper
only needs `session`):
```rust
/// Session key whose presence marks a session as authenticated by the OIDC code flow.
pub const AUTHENTICATED_SESSION_KEY: &str = "oidc_access_token";

/// True when a stored record belongs to an authenticated session (for SessionStore impls).
pub fn is_authenticated(record: &tower_sessions::session::Record) -> bool;

/// Same check on a live session (for handlers/middleware).
pub async fn is_session_authenticated(session: &Session) -> bool;
```
- `oidc_flow.rs` uses the public constant, so there is a single source of truth.
- Document that the key name is a stable contract from now on. Renaming it later is a breaking
  change.
- Optional: use `is_authenticated` in the built-in Postgres and Redis stores to give anonymous
  records the shorter TTL at the store level (see Phase 4).

**Tests.** Unit-test `is_authenticated` on hand-built `Record`s. Add an integration assertion in
`oidc_code_flow_tests.rs` that the record is anonymous before the callback and authenticated
after it.

---

## Phase 2 — Placeholder engine rewrite (0.9.0, breaking)

All four placeholder requests (skip comments, no injection, fail on unset, expose scan and
dry-run, typed placeholders) need the same component: a **TOML-aware lexer** in place of the
regex `HANDLEBAR_REGEXP` in `src/utils.rs:41`. Build it once and expose it.

### Bugs found while planning (fix in this phase)
1. **Double expansion.** `Config::from_toml` calls `replace_handlebars_with_env(...)` and then
   `.parse()`, and `FromStr::from_str` (`config/mod.rs:697`) substitutes again. If an env value
   contains `{{ OTHER }}`, `OTHER` gets expanded too: a second-order injection. `from_toml` should
   delegate to a single substitution pass.
2. **Comment injection** (the Copilot finding). The regex also matches inside `# … {{ VAR }}`
   comments. A value containing `\n` ends the comment and injects TOML keys.
3. **String-context injection.** This is the same class of bug outside comments. A value with
   `"` or `\n` placed inside `"…{{ VAR }}…"` breaks out of the string.
4. **Silent empty string.** An unset variable becomes `""` with only a WARN.

### 2a. The lexer: `src/config/placeholders.rs`
A small hand-written scanner that tracks the TOML lexical context while it walks the text:
- Comments: `#` outside a string, up to the end of the line. Placeholders inside are **skipped**
  and left untouched.
- Basic strings `"…"`, multi-line basic strings `"""…"""`, literal strings `'…'`, multi-line
  literal strings `'''…'''`, and handling of the `\"` escape in basic strings.
- Bare value position (to the right of `=`, or inside an array or inline table, outside any
  string).
- Key position (left of `=`, or inside `[table]` headers). Placeholders here are **rejected**
  (no dynamic keys).

Output:
```rust
pub struct Placeholder {
    pub name: String,            // "PORT"
    pub span: Range<usize>,      // byte range of `{{ … }}` in the source
    pub line: usize, pub column: usize,
    pub context: PlaceholderContext, // BareValue | BasicString | MultilineBasic | Literal | MultilineLiteral
    pub ty: PlaceholderType,     // see 2c
    pub default: Option<String>, // see 2b
}
pub fn placeholders(text: &str) -> Result<Vec<Placeholder>, PlaceholderError>;
```
Keep the existing name grammar `[A-Z0-9_]+` with optional whitespace, so existing files lex the
same way.

### 2b. Substitution that is safe for its context, and fails on unset variables
`substitute(text, resolver: impl Fn(&str) -> Option<String>) -> Result<String, PlaceholderErrors>`
- **Basic or multi-line basic string**: TOML-escape the value (`\\`, `\"`, control characters
  become `\n`, `\t`, `\uXXXX`). A newline can no longer break out.
- **Literal string**: TOML literal strings have no escapes. A value containing `'` (or a newline
  in single-line `'…'`) is an **error** naming the variable and the line, and suggesting a
  double-quoted string instead.
- **Bare value**: the value must lex as exactly one TOML scalar (integer, float, boolean, or
  datetime) and must not contain a newline, `#`, `=`, `[`, or `]`. Anything else is an error.
- **Unset variable**: an error. Collect every missing variable and report them all at once
  (`missing environment variables: DATABASE_URL (line 12), OIDC_SECRET (line 30)`) instead of
  stopping at the first.
- **Opt-in fallbacks** keep today's flexibility explicit:
  - `{{ VAR | "default" }}` uses the default when the variable is unset.
  - `{{ VAR? }}` allows unset and becomes an empty string (today's behaviour, now opt-in).
- Values never appear in errors or logs. Errors carry the name, line, and context only.

Migration note for the CHANGELOG: files that relied on unset → `""` must add `?` or a default.
Provide an escape hatch for one release: `AXUM_CONF_LEGACY_PLACEHOLDERS=1` restores
unset → `""`, logs a deprecation WARN, and is removed in 0.10.

### 2c. Typed placeholders
`PlaceholderType` is `String | Integer | Float | Bool | Inferred`:
- An explicit annotation wins: `{{ PORT:int }}`, `{{ RATIO:float }}`, `{{ DEBUG:bool }}`,
  `{{ NAME:str }}`.
- Otherwise the type is inferred from context: inside any string it is `String`; in a bare
  position it is `Inferred` (some scalar).
- At substitution time, a value that doesn't parse as its declared type is an error
  (`PORT: expected integer, got "80a"`).
- `{{ PORT }}` in `bind_port = {{ PORT }}` is a number because of its bare position. An
  annotation also gives a dry run a correctly-typed sentinel (see 2d).

### 2d. Public scan and dry-run API, so check-config needs no lexer of its own
In `axum_conf::config::placeholders` (re-exported at the crate root):
```rust
pub fn placeholders(text: &str) -> Result<Vec<Placeholder>, PlaceholderError>;
pub fn substitute(text: &str, resolver: impl Fn(&str) -> Option<String>) -> Result<String, PlaceholderErrors>;
pub fn dry_run(text: &str, resolver: impl Fn(&str) -> Option<String>) -> DryRunReport;

pub struct DryRunReport { pub entries: Vec<DryRunEntry>, pub errors: PlaceholderErrors }
pub struct DryRunEntry { pub placeholder: Placeholder, pub status: Resolved | Defaulted | Missing | TypeMismatch | Unsafe }
```
`dry_run` never returns the resolved values. It also has a config-level form:
```rust
impl<T: DeserializeOwned + Clone + Default> Config<T> {
    /// Substitute type-correct sentinels (0, 0.0, false, "x") for every placeholder
    /// and deserialize, to validate structure without real secrets.
    pub fn check_toml(text: &str, opts: CheckOptions) -> CheckReport;
}
```
With `check_toml`, a check-config tool can validate a file in CI with no environment present.
Missing variables are reported, and the shape is still checked.

### Files
- New: `src/config/placeholders.rs` (lexer, substitute, dry-run) and its unit tests.
- `src/utils.rs`: delete `HANDLEBAR_REGEXP` and `replace_handlebars_with_env`, or keep the
  latter as a thin `#[deprecated]` shim.
- `src/config/mod.rs`: `from_toml` and `FromStr` share one pass; fix the double expansion.
- `src/error.rs`: a `PlaceholderErrors` variant with structured entries.
- Docs: `docs/configuration/environment-vars.md` (syntax, types, defaults, safety rules) and
  `toml-reference.md`.

### Tests
- Proptest: for arbitrary values (including `"`, `'`, `\n`, `#`, `]`, `{{`), substitution into a
  basic string followed by parsing round-trips to the exact value and adds no keys.
- A placeholder in a comment is untouched even when its variable is unset.
- Every missing variable is reported with its line.
- Typed: `{{ PORT:int }}` with `"abc"` gives a type error; a bare `{{ X }}` with `"1\nfoo=2"`
  gives an `Unsafe` error.
- The value `{{ OTHER }}` is inserted literally and not expanded again (regression test for the
  double-expansion bug).
- Existing tests in `config/mod.rs:710+` get updated for fail-on-unset.

---

## Phase 3 — Strict mode for the flattened config (0.9.0, opt-in)

**Problem.** `Config<T>` uses `#[serde(flatten)] app: T`, and serde's `deny_unknown_fields`
does not work with `flatten`. A typo such as `[htpp]` or `bind_prot = 80` is silently ignored
today, and the built-in sections ignore unknown keys as well.

**Approach.** Support both options the request mentions, selected by load options:

```rust
pub struct LoadOptions {
    pub strict: bool,                 // reject unknown keys everywhere
    pub app_section: AppSection,      // Root (today) | Table("app")
}
Config::<T>::from_toml_with(text, &LoadOptions) -> Result<Config<T>>
Config::<T>::from_toml_file_with(env, &LoadOptions) -> Result<Config<T>>
```

1. **`AppSection::Table("app")`.** The app config lives in its own `[app]` table. Implement it
   with a two-step parse: `toml::Table` first, then remove `app` and deserialize `T` from it on
   its own (no flatten). Apps can then put `#[serde(deny_unknown_fields)]` on `T` themselves,
   and the built-in sections deserialize without flatten as well.
2. **`strict: true`** (works with either `AppSection`):
   - Parse to `toml::Table` once.
   - Deserialize the built-in sections (`http`, `logging`, `database`, `circuit_breaker`) and
     the remainder through **`serde_ignored`** (new small dependency). It reports every ignored
     path, including nested typos such as `http.oidc.redirect_url`. It works here because each
     piece is deserialized without `flatten`, which is the case `serde_ignored` handles
     reliably.
   - For `AppSection::Root`, `T` is deserialized from the remainder table (root keys minus
     known sections), also through `serde_ignored`.
   - Report every unknown path in one error, with a "did you mean" suggestion
     (Levenshtein ≤ 2 against the known keys at that level).
   - A section present in the file but compiled out by a feature (for example `[database]`
     without `postgres`) gets a specific message: `[database] requires the "postgres" feature`.
     Non-strict mode logs a WARN for this too, which is cheap and catches real mistakes.
3. Keep `from_toml` and `FromStr` unchanged (lenient, root). Strict mode stays off by default
   in 0.9. Consider making it the default in 1.0.
4. Have `Config::check_toml` (Phase 2d) accept `LoadOptions`, so check-config reports unknown
   keys and placeholder problems in one report.

**Tests.** Typo at the root, typo in `[http]`, typo in `[http.oidc]`, typo in `T` (root mode),
`[app]` mode with `deny_unknown_fields` on `T`, a compiled-out section, and lenient mode staying
backwards compatible.

---

## Phase 4 — Bounded, short-lived anonymous sessions (0.9.0)

**Problem.** `browser_redirect_middleware` inserts `oidc_return_url` into the session for every
unauthenticated HTML request (`browser_redirect.rs:79`), which makes tower-sessions persist a
record. Every session gets a fixed 1-hour inactivity expiry (`features.rs:186`). The
`MemoryStore` has no size limit, so crawlers or a flood of anonymous page loads grow the store
without bound.

### 4a. Configurable TTLs
New `[http]` fields (feature `session`):
```toml
session_ttl = "1h"             # authenticated inactivity expiry (today's hard-coded value)
session_anonymous_ttl = "10m"  # anonymous inactivity expiry (long enough for a login round-trip)
```
- `apply_session_layer` uses `session_ttl` as the layer default.
- Every place that writes to an **anonymous** session (the redirect's return URL; `login_handler`
  inserting PKCE, CSRF state, and nonce at `oidc_flow.rs:316–341`) calls
  `session.set_expiry(Some(Expiry::OnInactivity(anonymous_ttl)))`.
- The callback, after `cycle_id()` and storing the tokens (around `oidc_flow.rs:437–466`),
  resets the expiry to `session_ttl`. Logout clears the session as it does today.
- Validation: `session_anonymous_ttl <= session_ttl`, and both are greater than zero.

### 4b. Don't create sessions for assets and non-navigation requests
Tighten when the redirect fires (and therefore when a session is written):
- Only `GET` and `HEAD`.
- Prefer Fetch Metadata when it is present: redirect only when `Sec-Fetch-Mode: navigate` and
  `Sec-Fetch-Dest: document`. Fall back to `Accept: text/html` when the headers are absent.
- Skip Datastar and fetch requests (`datastar-request: true`, `X-Requested-With`). They get a
  plain 401 from the downstream auth layer instead of a redirect.
- Skip asset-looking paths through a configurable list,
  `[http.oidc] redirect_skip_extensions = ["js","css","map","png","jpg","svg","ico","woff","woff2","webp"]`,
  in addition to the static-dir routes already skipped.

### 4c. Stop writing the return URL to the session (recommended)
Pass the return URL on the redirect instead: `Location: /auth/login?return_to=%2Fdashboard`.
`login_handler` validates it with `is_safe_local_path` and only then stores it next to the PKCE
verifier (that session has to exist anyway). The redirect then never creates a session; only a
real visit to the login route does. The query string is safe to use here because Phase 1 keeps
it out of the logs.

### 4d. Bound the in-memory store
`SessionStoreConfig::Memory` gets an optional cap:
```toml
[http.session_store]
type = "memory"
max_anonymous = 10000   # default 10_000; 0 = unlimited
```
Implement it as a `BoundedMemoryStore` wrapper (`src/fluent/session_store.rs`, no new
dependency). It counts anonymous records using `is_authenticated(record)` from Phase 1b. When
over the cap, it evicts the anonymous records closest to expiry first; authenticated records are
never evicted. It also gets a periodic expired-record sweep, which today's `MemoryStore` lacks
(it only checks expiry on load). The Postgres and Redis stores already enforce the TTL through
the record's expiry, so 4a bounds them.

**Tests.** An unauthenticated HTML navigation produces no session cookie (with 4c). An asset
request or a Datastar request produces no session. The login route sets an anonymous expiry, and
after the callback the expiry equals `session_ttl` (assert on the cookie's `Max-Age` or the
record's `expiry_date`). Bounded store: inserting N+1 anonymous records evicts one and never
evicts an authenticated record.

---

## Phase 5 — Public hooks for middleware position (0.9.0)

**Problem.** Apps that want a layer at a specific depth have two options today: give up
`setup_middleware()` and call 27 `setup_*` methods by hand, or use `.layer()` afterwards, which
puts the layer outside everything, including `catch_panic`.

**Design: named slots.** The order can still change internally, but a slot's guarantees
(what has already run and what hasn't) are a public contract.

```rust
#[non_exhaustive]
pub enum MiddlewareSlot {
    /// route_layer, innermost: identity resolved, browser redirect done. For authz / tenant checks.
    AfterAuth,
    /// layer between session (9) and user-span (8): session available, identity NOT yet resolved.
    AfterSession,
    /// layer between request shaping (10–16) and session: body limits/decompression applied.
    BeforeSession,
    /// layer between helmet (18) and logging (19): runs inside the http_request span.
    InsideRequestSpan,
    /// layer between request-id (24) and rate limiting (23): request id + client IP known,
    /// nothing else has run. For edge filtering.
    Edge,
}

impl<S> FluentRouter<S> {
    pub fn with_middleware_at<L>(self, slot: MiddlewareSlot, layer: L) -> Self
        where L: Layer<Route> + Clone + Send + Sync + 'static, /* same bounds as .layer() */;
    pub fn with_middleware_fn_at<F, Fut>(self, slot: MiddlewareSlot, f: F) -> Self; // axum::middleware::from_fn sugar
}
```
- Storage: `hooks: BTreeMap<MiddlewareSlot, Vec<Box<dyn FnOnce(Router<S>) -> Router<S> + Send>>>`
  on `FluentRouter`. Type erasure is needed because each layer has its own type.
  `setup_middleware()` calls `self.apply_hooks(slot)` at each slot boundary. Several layers in
  one slot apply in registration order, and the first registered is the innermost; document
  this.
- `AfterAuth` uses `route_layer`, so it shares the existing route-layer caveat: it covers only
  routes added *before* `setup_middleware()`. Document that.
- Hooks must be registered before `setup_middleware()`. Registering one afterwards logs a WARN
  (or returns an error from `setup_middleware`) so it isn't silently dropped.
- `MIDDLEWARE_ORDER`: add hook rows (for example `5a · hook: AfterAuth`) so the generated
  CLAUDE.md table shows where each slot sits. Extend the `Step` struct with
  `kind: Builtin | Hook`.
- Later phases use these slots for their own placement (Phase 7's allowed-hosts check sits
  next to `Edge`).

**Tests** (`ordering.rs`): for each slot, register a layer that records whether
`AuthenticatedIdentity`, `Session`, the `x-request-id` header, and the current span are visible,
then assert the documented guarantees. Also test that a panic in a hook layer is caught by
`catch_panic` (every slot is inside it).

---

## Phase 6 — Metrics (0.9.0)

### 6a. Default buckets for facade histograms
**Problem.** A `metrics::histogram!` recorded through the facade renders as a Prometheus
*summary* unless a `[[http.metrics_buckets]]` entry matches it (`observability.rs:30–80`).
**Change.**
- New `[http] metrics_default_buckets: Option<Vec<f64>>`. Default: a general-purpose
  latency set (`[0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1, 2.5, 5, 10]`, the same as
  `SECONDS_DURATION_BUCKETS`). Applied with `PrometheusBuilder::set_buckets(...)`. Per-metric
  `metrics_buckets` still override it, and the built-in duration matcher stays as it is.
- `metrics_default_buckets = []` opts back into summaries (today's output).
- That means always going through `build_custom_metrics_recorder`. Retire the
  `is_custom() == false` path that uses `axum_prometheus::Handle::default()`, and update the
  "byte-for-byte identical" promise in the docs. This is a behavioural change to `/metrics`
  output, so give it a clear CHANGELOG entry.
- Validation: buckets are finite, strictly increasing, and non-empty unless explicitly `[]`.

### 6b. A separate metrics listener
**Change.**
- New `[http] metrics_bind_addr: Option<String>` (for example `"0.0.0.0:9090"`). When it is set:
  - `setup_metrics()` still installs the metrics **layer** on the main router but does **not**
    route `/metrics` there.
  - `start()` binds a second `TcpListener` and serves a small router with only
    `metrics_route` (still wrapped in `metrics_basic_auth` when configured). It uses the same
    `ShutdownNotifier`, so both listeners drain together. If the bind fails, startup fails.
  - The main port returns 404 for `/metrics`, and `browser_redirect`'s skip list stops listing
    it.
- For users who serve the router themselves (`into_inner()`), add
  `FluentRouter::take_metrics_router() -> Option<Router>` so they can bind it where they like.
- Docs: Kubernetes `deployment.md`, with a named `metrics` container port, a ServiceMonitor that
  targets it, and a NetworkPolicy that restricts it to the Prometheus namespace. That last part
  is what removes the security exposure.
- Validation: `metrics_bind_addr` must differ from the main bind address and port.

### 6c. A test helper that doesn't install the global recorder
**Problem.** `INSTALLED_METRICS` and `PREFIX_SET` are process globals. Tests that need metrics
interfere with each other, and the docs tell people to switch metrics off in tests.
**Change.**
- Add `metrics = "0.24"` as an optional dependency under the `metrics` feature. It is a dev-dep
  today; version 0.24 unifies with axum-prometheus.
- New `axum_conf::testing` module (feature `metrics`, plus a `test-util` feature if keeping it
  out of the default docs is preferred):
  ```rust
  pub struct LocalMetrics { handle: PrometheusHandle, _guard: metrics::LocalRecorderGuard<'static> }
  impl LocalMetrics {
      pub fn new(http: &HttpConfig) -> Self; // builds via configure_metrics_recorder(...).build_recorder(),
                                             // sets it as the thread-local default recorder
      pub fn render(&self) -> String;
      pub fn handle(&self) -> PrometheusHandle;
  }
  ```
- `FluentRouter::with_metrics_handle(handle)` makes `setup_metrics()` use the injected handle
  and skip `INSTALLED_METRICS`. The layer is built with `with_metrics_from_fn(|| handle)`.
- Document the caveat: thread-local recorders need a current-thread runtime (`#[tokio::test]`,
  the default flavour). Recordings from spawned tasks on other threads aren't captured.
- Fix `PREFIX_SET` so a local build still gets the prefixed metric names.

**Tests.** Two tests that each use `LocalMetrics` run in parallel without seeing each other's
counters. `metrics_install_tests.rs` still passes. A facade histogram renders `_bucket{le=…}`
by default and renders as a summary with `metrics_default_buckets = []`. The separate listener
serves `/metrics`, and the main port returns 404 (real TCP, in `tests/`).

---

## Phase 7 — Edge hardening (0.9.x)

Build these three in order. The client-IP extractor is a prerequisite for the other two.

### 7a. Client-IP extractor with trusted-proxy hops
**Problem.** `GovernorLayer::new(governor_conf)` (`control.rs:91`) keys on the TCP peer. Behind
an ingress, every client shares the ingress IP, so rate limiting is effectively global. Logs
don't show the real client either.

**Config:**
```toml
[http.client_ip]
source = "x-forwarded-for"      # | "forwarded" (RFC 7239) | "x-real-ip" | "peer"
trusted_proxies = ["10.0.0.0/8", "fd00::/8"]
max_hops = 2                     # walk at most this many trusted proxies from the right
```
**Algorithm.** Start with the peer IP from `ConnectInfo`. If the peer is not in
`trusted_proxies`, it is the client, and the headers are ignored. Otherwise walk the header's
address list **from right to left**, skipping addresses in `trusted_proxies`, for at most
`max_hops` entries. The first untrusted address is the client. If the header is malformed or
missing, fall back to the peer. Never trust the left-most entry on its own: an attacker controls
it.

**Pieces.**
- `src/fluent/client_ip.rs`: middleware that inserts `ClientIp(IpAddr)` into the extensions,
  and a public `ClientIp` extractor (`FromRequestParts`; `Option<ClientIp>` handles oneshot
  tests that have no `ConnectInfo`).
- New `HttpMiddleware::ClientIp` step placed just inside request-id, so rate limiting, allowed
  hosts, and logging all see it.
- Rate limiting gets a custom `tower_governor::KeyExtractor` that reads `ClientIp`. With
  `source = "peer"`, behaviour is the same as today. This also removes the "no ConnectInfo in
  oneshot" special case: when the IP is missing, skip limiting instead of failing.
- The logging span gets a `client_ip` field.
- `proxy_oidc` keeps its own `trusted_proxies`, which validate the *peer*. Share the CIDR
  matching helper, and document how the two settings differ.

**Tests.** Table tests for the hop walk (spoofed left-most entry, chains of trusted proxies,
`max_hops` limit, IPv6, malformed entries, `Forwarded` with `for="[2001:db8::1]:1234"`).
Rate-limit tests where two clients behind one trusted proxy get separate buckets.

### 7b. `allowed_hosts` with probe exemptions
**Config:**
```toml
[http]
allowed_hosts = ["app.example.com", "*.example.com"]   # empty = disabled (default)
allowed_hosts_exempt_paths = []                        # liveness/readiness are always exempt
```
- Middleware `setup_allowed_hosts` (core, no feature flag), as a new `HttpMiddleware::AllowedHosts`
  step outside rate limiting and inside client-IP and request-id. Bad hosts are rejected before
  they use up rate-limit tokens, and the rejection still carries a request id.
- Host resolution: `uri().authority()` (HTTP/2 `:authority`), otherwise the `Host` header. Strip
  the port, lowercase, and drop a trailing dot. `X-Forwarded-Host` is honoured **only** when the
  peer is trusted according to 7a's `trusted_proxies`.
- Matching: an exact name, or a `*.suffix` wildcard (matches subdomains, not the apex). IP
  literals are allowed as exact entries.
- Exemptions: `liveness_route` and `readiness_route` are always exempt, because kubelet probes
  use the pod IP as the host. Liveness already runs outside this layer (position 25), but
  readiness doesn't, so exempt it by path. With 6b enabled, the metrics listener is a separate
  router and unaffected.
- Response: `400 Bad Request` with the standard error body (Django's convention; see Decisions).
  WARN log with the rejected host, truncated to 255 bytes and sanitized.
- Validation: entries must be well-formed hostnames or IPs. Warn when `allowed_hosts` is empty in
  production? No. Keep it quiet; it is opt-in.

**Tests.** Allowed, rejected, wildcard, port stripping, `:authority`, probe exemptions with a
foreign host, and `X-Forwarded-Host` ignored from an untrusted peer and honoured from a trusted
one.

### 7c. A shutdown cutoff that ends only event streams
**Problem.** `start()` (`builder.rs:224`) waits for every connection to drain, up to
`shutdown_timeout`. SSE and Datastar streams never finish on their own, so any open stream holds
shutdown for the whole timeout, and then everything is dropped, normal in-flight requests
included.

**Change.**
- New `[http] shutdown_stream_cutoff: Option<Duration>`, default `"0s"`. After
  `ShutdownPhase::Initiated` plus the cutoff, every *streaming* response body ends cleanly. The
  body returns `None`, so the chunked terminator is sent and `EventSource` or Datastar clients
  reconnect, ideally to another pod. Ordinary requests keep draining under `shutdown_timeout`.
  `shutdown_stream_cutoff = "off"` (or `None`) keeps today's behaviour.
- What counts as a streaming response: `Content-Type: text/event-stream` (covers SSE and Datastar
  streams), or a response carrying a `axum_conf::LongLivedStream` extension marker, which apps
  can attach to other streaming bodies such as NDJSON.
- Implementation: a `StreamCutoffLayer` (new `HttpMiddleware::StreamCutoff` step) holds a clone
  of `ShutdownNotifier::cancellation_token()`. For matching responses it wraps the body in a
  `CutoffBody<B>` that polls `token.cancelled()` followed by `sleep(cutoff)` alongside the inner
  body, and returns end-of-stream when the cutoff fires. Place it outside compression, so the
  compressor flushes and finishes its frame, and inside logging, so the span records the early
  end. WebSockets (upgraded connections) are out of scope; document that.
- Responses that *start* after shutdown is initiated with a streaming content type end
  immediately after the headers. Optionally add a `retry:` hint event first.
- Emit a new phase? No. Reuse `Initiated`. Add a `debug!` count of the streams that were cut.

**Tests** (`tokio::test(start_paused = true)`): open an SSE response, emit `Initiated`, and
assert the body ends after `cutoff`. A normal slow request in flight at the same time completes
normally. Use real TCP in `tests/` to check that `start()` returns well before
`shutdown_timeout` when only streams were open.

---

## Cross-cutting checklist

- **New config fields** go in `HttpConfig` / `LoggingConfig` with `#[serde(default = …)]`,
  builder methods (`with_…`) where similar ones exist, `validate()` rules, and the
  `toml-reference.md` docs.
- **New `HttpMiddleware` variants** (`ClientIp`, `AllowedHosts`, `StreamCutoff`) need
  `include`/`exclude` support, dependency checks in `HttpMiddlewareConfig::validate`
  (`AllowedHosts` with `X-Forwarded-Host` trust needs `ClientIp`), `MIDDLEWARE_ORDER` rows, and
  a regenerated CLAUDE.md table.
- **Benches:** add `allowed_hosts`, `client_ip`, and `stream_cutoff` to
  `benches/middleware_overhead.rs`, since they sit on every request.
- **Docs:** `docs/middleware/security.md` (allowed hosts, client IP, query redaction),
  `docs/features/sessions.md` (TTLs, bounded store, the marker),
  `docs/kubernetes/graceful-shutdown.md` (stream cutoff), `docs/middleware/observability.md`
  (default buckets, separate listener, `LocalMetrics`),
  `docs/configuration/environment-vars.md` (the new placeholder rules).
- **CHANGELOG:** one `0.9.0` entry with a "Breaking / behavioural changes" section that lists
  fail-on-unset placeholders, default histogram buckets, the anonymous session TTL, and the
  default stream cutoff, each with its opt-out.

## Decisions

The open questions were resolved in favour of the recommended defaults:

1. **Optional placeholder syntax:** both `{{ VAR | "default" }}` (default when unset) and
   `{{ VAR? }}` (unset allowed, becomes `""`) are supported.
2. **Strict mode default:** off in 0.9 (opt-in through `LoadOptions`), on by default in 1.0.
3. **`[app]` table:** explicit opt-in through `LoadOptions` (`AppSection::Table("app")`) only.
   No auto-detection, because it is ambiguous.
4. **Default histogram buckets:** on by default. `metrics_default_buckets = []` opts back into
   summaries.
5. **Stream cutoff:** on by default at `0s`. `shutdown_stream_cutoff = "off"` keeps the old
   behaviour.
6. **Rejection status for allowed hosts:** `400 Bad Request`.
7. **Return URL:** passed as `?return_to=` on the login redirect, not stored in the session
   (Phase 4c).

## Implementation notes

Where the implementation differs from the plan above, or found more:

- **Release shape.** All phases landed on one branch under CHANGELOG `[Unreleased]`, rather
  than Phase 1 shipping separately as 0.8.5. The version in `Cargo.toml` is unchanged.
- **Phase 3 found a bug.** `HttpConfig::middleware` was `#[serde(flatten)]`ed, so the documented
  `[http.middleware] exclude = [...]` table was silently ignored. It is now a plain table, and the
  old `Include`/`Exclude` keys under `[http]` still load with a deprecation warning. Unknown keys
  are not detected inside `[[http.directories]]` or `[http.session_store]` (serde `flatten` and
  internal tagging hide them). "Did you mean" suggestions cover the root and one level into a
  section.
- **Phase 4.** The anonymous-record cap is `[http] session_max_anonymous`, not a field of
  `[http.session_store]`, so `SessionStoreConfig::Memory` keeps its shape. It defaults to 10 000
  only when the OIDC auth code flow is enabled: without OIDC every session lacks the marker
  (a shopping cart, for example) and must not be evicted. For the same reason the anonymous TTL
  is applied only to the session the login route creates.
- **Phase 5 found a bug.** The span's `user` field was never recorded for route-layer auth.
  `setup_user_span` is now the innermost `route_layer`, and it records on the request span
  captured by the logging layer, because inside the session layer `Span::current()` is
  tower-sessions' `call` span.
- **Phase 6.** `LocalMetrics` lives in `axum_conf::testing` under the `metrics` feature (no
  separate `test-util` feature) and leaks one small recorder per instance to get a `'static`
  guard.
- **Phase 7.** When no peer address is available, rate limiting still fails as before rather
  than skipping. The optional `retry:` hint before a stream ends was not added. The stream
  cutoff is tested at the layer level and through the full stack via the shutdown notifier,
  not with a real `start()` plus a signal.
- **Not run in development:** the Keycloak-backed integration tests (`oidc_tests`,
  `oidc_code_flow_tests`). The sandbox could not pull `quay.io/keycloak/keycloak` (HTTP 403).
  Every other unit, doc, and integration test, including the Postgres and Redis containers,
  passes.

