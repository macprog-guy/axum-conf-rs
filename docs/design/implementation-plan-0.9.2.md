# Implementation plan: observability and trust-anchor fixes (0.9.1 → 0.9.2)

Status: implemented in 0.9.2 · Written 2026-12-03 against `0.9.1` (`a8dc000`, tag `v0.9.1`)

Source: drr-authproxy REVIEW (OBS-4, OBS-5, SEC-10) and its 0.9 upgrade plan. Four
changes, all intended to be non-breaking, released together as 0.9.2.

| # | Change | Review ref | Main files | Breaking? |
| --- | --- | --- | --- | --- |
| 0 | Fix CHANGELOG: release the 0.9.1 entries | — | `CHANGELOG.md` | No |
| 1 | Stop two false startup warnings | OBS-4 | `src/config/http/mod.rs`, `src/fluent/builder.rs` | No |
| 2 | OIDC refresh failure/success counters | OBS-5 | `src/fluent/oidc_flow.rs`, `src/fluent/auth.rs` | No |
| 3 | Warn when a registered session store/layer is never installed | — | `src/fluent/builder.rs`, `src/fluent/session_layer.rs` | No |
| 4 | `[http.proxy_oidc] require_trust_anchor` | SEC-10 | `src/config/http/proxy_oidc.rs`, `src/config/http/mod.rs`, `src/fluent/auth.rs` | See note 4.1 |

Order: 0 → 1 → 3 → 4 → 2 (smallest and most isolated first; 2 touches the OIDC hot path
and needs the most test scaffolding). One commit per change.

Each change ends with `make lint`, `cargo test --all-features`, `cargo test --lib` (default
features, which is where the `cfg(not(feature = …))` tests run), a build with
`--no-default-features --features tower-http-06,production`, a CHANGELOG entry under
`## [0.9.2]`, and the docs listed for it. None of them adds a middleware step, so
`MIDDLEWARE_ORDER` / the CLAUDE.md table do not change.

---

## Findings that change the brief

1. **The CHANGELOG never got a 0.9.1 section.** `v0.9.1` is tagged (`a8dc000`, 2026-12-02),
   but its entries (`with_session_layer`, `with_session_store` deferral, `exclude =
   ["session"]` fix) are still under `## [Unreleased]`. Step 0 fixes that before adding 0.9.2.
2. **An explicitly empty `shared_secret` already fails validation.**
   `HttpConfig::validate` (`src/config/http/mod.rs:793-806`) returns an error when
   `shared_secret` is present but empty or whitespace-only, whatever the environment. That
   covers `shared_secret = ""` and `"{{ VAR? }}"` with `VAR` unset. Only an **absent**
   secret (with no `trusted_proxies`) gets the warn-only behaviour today. The brief says
   empty secrets are also warn-only; that's out of date. Effect on the plan: see 4.3 (check
   order) and 4.6 (the "false" tests cover only the absent form).
3. **Adding a public field to `HttpProxyOidcConfig` is technically a semver-major change.**
   The struct is exhaustive and every field is `pub`. Downstream code that builds it with a
   full struct literal (no `..Default::default()`) stops compiling. See 4.1.
4. **A refreshed ID token isn't verified at refresh time.** `refresh_tokens` stores
   `response.id_token()` without checking it. The only check runs afterwards, in
   `session_to_identity`'s signature re-verification. So `id_token_invalid` has to be
   recorded there, scoped to "just refreshed in this request". See 2.2.
5. The pasted brief is cut off after "For each: a CHANGELOG entry under 0.9.2, docs
   updates (…)". I've read it as "plus tests", which matches the test requirements given
   for each item.

---

## 0. CHANGELOG housekeeping

- Rename `## [Unreleased]` to `## [0.9.1] - 2026-12-02`. Add a fresh empty `## [Unreleased]`
  above it.
- Add the link references at the bottom: `[0.9.1]: …/compare/v0.9.0...v0.9.1` and
  `[Unreleased]: …/compare/v0.9.1...HEAD`. Use the same format as the existing links.

## 1. Stop the two false startup warnings (OBS-4)

### 1.1 CORS warning
`src/config/http/mod.rs:843-849`: wrap the `if self.cors.is_none() { warn!(…) }` block in
`#[cfg(feature = "cors")]`. Without the feature, no CORS layer is installed, so there are
no "permissive defaults" to warn about.

Decided (decision 3): also skip it when CORS is excluded in `[http.middleware]`
(`self.middleware.as_ref().is_none_or(|m| m.is_enabled(HttpMiddleware::Cors))`). It costs one line.

### 1.2 Rate-limit line
`src/fluent/builder.rs:289`, in `start()`:

```rust
#[cfg(feature = "rate-limiting")]
if self.is_middleware_enabled(HttpMiddleware::RateLimiting) {
    tracing::info!("Max req/s: {}", self.config.http.max_requests_per_sec);
}
```

Leave `Bound to` and `Waiting for connections` unchanged. Check that the `HttpMiddleware`
import doesn't become unused under `--no-default-features`, because `cargo hack clippy
--each-feature` runs with `-D warnings`.

### 1.3 Tests (`tracing-test` is already a dev-dependency)
- `#[cfg(not(feature = "cors"))] #[traced_test]`: `Config::default().http.validate()` (or
  load from a TOML string with no `[http.cors]`) → `!logs_contain("No CORS configuration")`.
- `#[cfg(feature = "cors")]`: the same config still logs the warning (a regression guard).
- `Max req/s` lives in `start()`, which binds a socket. Rather than testing `start()`,
  move the three startup lines into a small `fn log_startup_banner(&self, bind_addr)`.
  Unit-test it with `#[traced_test]` for three cases: the feature off, the feature on but
  `exclude = ["rate-limiting"]`, and the feature on and the middleware enabled.

### 1.4 Docs / CHANGELOG
- `### Fixed`: both warnings, with a note that `Bound to` / `Waiting for connections` are
  unchanged.
- Check `docs/troubleshooting.md` for any mention of these lines.

---

## 2. OIDC refresh counters (OBS-5)

### 2.1 Metric names and labels
- `axum_conf_oidc_refresh_failures_total{reason}`. `reason` is a closed set, defined as a
  `&'static str`-returning enum so nothing request-derived can leak into it:

  | reason | When |
  | --- | --- |
  | `invalid_grant` | Token endpoint returned OAuth error `invalid_grant` (refresh token expired or revoked) |
  | `idp_error` | Any other OAuth error response, an unparseable response, or a non-2xx status |
  | `transport` | Couldn't reach the IdP (connect, TLS or timeout) |
  | `not_configured` | `exchange_refresh_token` refused because there's no token endpoint |
  | `id_token_invalid` | Refresh succeeded but the new ID token failed signature re-verification (see 2.2) |
  | `no_refresh_token` | Token expired with no refresh token or no OIDC client in the session (the existing `_ =>` arm) |

  `no_refresh_token` isn't a refresh "failure" in the IdP sense. It's counted anyway
  (decision 2), because those sessions get logged out silently too, and the label makes it
  easy to filter out.

- `axum_conf_oidc_refresh_success_total`, with no labels. It's cheap (one increment in the
  `Ok` arm), and it lets you read the failure ratio as
  `failures / (failures + success)`.

Never label with user, session id, token, issuer URL or error text.

### 2.2 Code changes (`src/fluent/oidc_flow.rs`)
1. Add `pub(crate) enum RefreshFailure { InvalidGrant, IdpError, Transport, NotConfigured }`
   with `fn as_label(&self) -> &'static str`.
2. Change `refresh_tokens` to return `Result<RefreshedTokens, RefreshFailure>`, or keep
   `crate::Result` and carry the classification alongside it. It's `pub(crate)`, so either
   works. Map the error:
   - `.exchange_refresh_token(..)` `Err` → `NotConfigured`
   - `RequestTokenError::ServerResponse(r)` → check `r.error()`: `InvalidGrant` →
     `InvalidGrant`, anything else → `IdpError`
   - `RequestTokenError::Request(_)` → `Transport`
   - `RequestTokenError::Parse(..)` / `Other(_)` → `IdpError`

   Keep a `tracing::debug!(error = %e, reason = …)` so the detail still shows up in logs.
   The current code drops it entirely (`Err(_)`).
3. Add a small recorder module, all of it gated with `#[cfg(feature = "metrics")]`, plus
   no-op twins under `cfg(not(...))` so call sites don't need cfg noise:
   ```rust
   pub(crate) const REFRESH_FAILURES: &str = "axum_conf_oidc_refresh_failures_total";
   pub(crate) const REFRESH_SUCCESS: &str  = "axum_conf_oidc_refresh_success_total";
   pub(crate) fn describe_refresh_metrics() { metrics::describe_counter!(…); … }
   pub(crate) fn record_refresh_failure(reason: &'static str) { metrics::counter!(REFRESH_FAILURES, "reason" => reason).increment(1) }
   pub(crate) fn record_refresh_success() { … }
   ```
   `oidc_flow` is compiled only with `keycloak`, so the effective gate is
   `all(feature = "keycloak", feature = "metrics")`. The `metrics` crate is already an
   optional dependency behind the `metrics` feature.
4. In `session_to_identity`:
   - In the `Err(reason)` arm, call `record_refresh_failure(reason.as_label())` before
     `session.flush()`.
   - In the `_ =>` arm, call `record_refresh_failure("no_refresh_token")`.
   - In the `Ok` arm, set `let mut just_refreshed = true;` instead of recording success
     straight away.
   - In the signature re-verification block, if the result is `Invalid` and
     `just_refreshed` is true, record `id_token_invalid`. Otherwise, record success once
     identity building gets past verification. This keeps success and failure mutually
     exclusive for each refresh attempt.
5. **HELP/TYPE.** `setup_middleware()` runs `setup_oidc` (#5 in the CLAUDE.md table)
   *before* `setup_metrics` (#25). A describe call made at OIDC setup would therefore reach
   the no-op recorder when the global recorder is installed by `setup_metrics`. Instead,
   call `describe_refresh_metrics()` from `setup_metrics()`, right after the recorder or
   handle is in place, under `#[cfg(feature = "keycloak")]`, and only when
   `config.http.oidc` has a `redirect_uri` (code flow). With `LocalMetrics`, the recorder
   is already the thread default, so either place works in tests. The Prometheus exporter
   writes `# TYPE … counter` for every counter it renders, and `describe_counter!` adds the
   `# HELP` line.

### 2.3 Tests
`LocalMetrics` is thread-local, so use the default current-thread `#[tokio::test]`.
- **Unit tests** (in `oidc_flow.rs` `mod tests`, `cfg(feature = "metrics")`):
  - `RefreshFailure` mapping: build `RequestTokenError` values directly (`ServerResponse`
    with `invalid_grant` / `invalid_client`, `Parse`, `Other`) and assert the label.
  - Recorder: create a `LocalMetrics`, call `describe_refresh_metrics()`,
    `record_refresh_failure("invalid_grant")` twice and `record_refresh_success()` once.
    Assert that `render()` contains the `# HELP` / `# TYPE … counter` lines,
    `…_failures_total{reason="invalid_grant"} 2` and `…_success_total 1`.
- **Middleware-level test, no Keycloak:** start a local axum stub on `127.0.0.1:0` that
  serves `.well-known/openid-configuration`, a JWKS and a `/token` endpoint returning
  `400 {"error":"invalid_grant"}`. Build the router with `LocalMetrics` and seed a session
  whose expiry is in the past and which has a refresh token. Send one request, then assert
  the counter is 1 and the session is cleared. If building `OidcClient` against a stub is
  too costly (it needs discovery, JWKS and a signed ID token), drop this test. The unit
  tests and the existing Keycloak testcontainer flow cover the wiring. Note the choice in
  the PR.
- The `with_metrics = false` path is a facade no-op. Add no test for it, but make sure
  nothing panics.

### 2.4 Docs / CHANGELOG
- `docs/middleware/observability.md`: add an "OIDC session refresh metrics" subsection
  under the metrics section. Include both names, the reason table, the ratio PromQL
  (`sum(rate(axum_conf_oidc_refresh_failures_total[5m])) / (… + sum(rate(axum_conf_oidc_refresh_success_total[5m])))`),
  and a sample alert. State that it needs both the `metrics` and `keycloak` features.
- CHANGELOG `### Added`.

---

## 3. Warn when a registered session store/layer is never installed

### 3.1 Code
`SessionSetup` (`src/fluent/session_layer.rs`) already tracks `custom` and `applied`. Note
that `setup_session_handling()` does `custom.take()`, so after it runs `custom` is `None`.
`custom.is_some() && !applied` is therefore exact.

- Add a helper in `session_layer.rs`:
  ```rust
  #[cfg(feature = "session")]
  pub(crate) fn warn_if_session_unapplied(&self) {
      if self.session.custom.is_some() && !self.session.applied {
          tracing::warn!("with_session_store / with_session_layer was called but setup_session_handling() \
                          never ran: the application runs WITHOUT a session layer. Call setup_middleware() \
                          or setup_session_handling() before into_inner()/start().");
      }
  }
  ```
- Call it at the top of `into_inner()` (`builder.rs:629`) and `start()` (`builder.rs:253`).
  Those are the only consuming accessors: there's no `into_router`/`into_service` today.
  Both take `self`, so each router can warn at most once and needs no `Once`/flag. If an
  `into_*` accessor is added later, it must call the helper too. Say so in the helper's
  doc comment.
- Gate the calls with `#[cfg(feature = "session")]`.

### 3.2 Tests (`src/fluent/tests/middleware/sessions.rs`, `#[traced_test]`)
- `with_session_store(MemoryStore::default())`, then `into_inner()` without
  `setup_session_handling()` → logs contain the warning, exactly once
  (`logs_assert` that counts matching lines).
- The same, with `setup_session_handling().await` before `into_inner()` → no warning.
- No store registered, `into_inner()` → no warning.

### 3.3 Docs / CHANGELOG
- `docs/features/sessions.md`, in the custom store/layer section: "If you compose the stack
  by hand, you must call `setup_session_handling()`; otherwise a warning is logged and no
  session layer is installed."
- CHANGELOG `### Changed`, or `### Added` (new warning).

---

## 4. `[http.proxy_oidc] require_trust_anchor` (SEC-10)

### 4.1 Field and semver
Add to `HttpProxyOidcConfig`:
```rust
/// Refuse to start unless `trusted_proxies` or a non-empty `shared_secret` is set.
/// Default `false` in 0.9.x; becomes `true` in 0.10.
#[serde(default)]
pub require_trust_anchor: bool,
```
and set `require_trust_anchor: false` in `impl Default`. Also update the in-crate struct
literals in `src/fluent/proxy_oidc.rs` tests (lines 238-354), or switch them to
`..Default::default()`.

**Semver:** this is a new public field on an exhaustive struct. TOML users and
`..Default::default()` users aren't affected, but a downstream full struct literal breaks.
Options:
- (a) Accept it as a minor technicality in a patch release (common in practice) and run
  `cargo semver-checks` to confirm it's the only break.
- (b) Release as 0.10.0-pre instead. That defeats the purpose.
- (c) Add `#[non_exhaustive]` now. That is itself breaking, so do it in 0.10.

Decided: (a) (decision 1). In the same CHANGELOG entry, add a 0.10 note that the struct
becomes `#[non_exhaustive]`.

### 4.2 Validation (`HttpConfig::validate`, `src/config/http/mod.rs:628`)
Add the check, independent of `RUST_ENV` / `is_production`:
```rust
if let Some(proxy) = &self.proxy_oidc
    && proxy.require_trust_anchor
    && !proxy.has_trust_anchor()
{
    return Err(Error::config(
        "[http.proxy_oidc] require_trust_anchor = true, but no trust anchor is configured: \
         set trusted_proxies (CIDR ranges of the proxy) or a non-empty shared_secret."));
}
```
`has_trust_anchor()` already treats missing, empty and whitespace-only secrets as absent, so
it covers all three missing forms.

### 4.3 Check order (because of finding 2)
Put the new check **before** the existing empty-secret check (`mod.rs:793-806`). With
`require_trust_anchor = true` and `shared_secret = ""`, the operator then gets the message
that names both settings. With the flag off, the existing empty-secret error still fires,
exactly as today.

### 4.4 Runtime warning (`src/fluent/auth.rs:337-351`)
When `!has_trust_anchor()`, the flag must be `false` (otherwise validate would have
failed). Keep both existing environment-specific warnings. In each branch, add one extra
`warn!` (or extend the message): "[http.proxy_oidc] has no trust anchor. Set
require_trust_anchor = true to refuse this at startup; it becomes the default in 0.10."
Phrase it as a deprecation of the current default.

### 4.5 Deserialization / strict mode
Check that the 0.9 strict-mode key list for the flattened config (phase 3 of the 0.9 plan)
picks up the new key automatically. If it uses a hand-maintained allow-list, add
`require_trust_anchor` to it.

### 4.6 Tests (`src/config/http/proxy_oidc.rs` `mod tests` + `src/fluent/proxy_oidc.rs`)
Parse from TOML so the serde default is exercised:
- `require_trust_anchor = true` with these settings refuses. The error names
  `trusted_proxies` **and** `shared_secret`.
  - no `shared_secret`
  - `shared_secret = ""`
  - `shared_secret = "   "`
  - `shared_secret = "{{ UNSET_VAR? }}"` (the real-world form)
- `true` + `shared_secret = "s3cret"` → `Ok`.
- `true` + `trusted_proxies = ["10.0.0.0/8"]` → `Ok`.
- `true` refuses whatever the environment is: run the refusal case with `is_production`
  both true and false. Use whichever hook the existing env tests use; don't mutate
  `RUST_ENV` in parallel tests.
- `false` (default), with no `shared_secret` and no `trusted_proxies`:
  - `validate()` is `Ok`.
  - Non-production: a request with `X-Auth-Request-User` gets an identity, and the
    deprecation warning is logged (`#[traced_test]`).
  - Production: the same request gets no identity (fail-closed), and the warning is logged.
- `false` + `shared_secret = ""` still fails with the **existing** message. This pins
  finding 2 so the "keep current behaviour" promise is literal.
- A default-config test: `HttpProxyOidcConfig::default().require_trust_anchor == false`.

### 4.7 Docs / CHANGELOG
- `docs/configuration/toml-reference.md` (`[http.proxy_oidc]` block, about lines 144-165):
  add `# require_trust_anchor = false  # Refuse to start without trusted_proxies/shared_secret (default true in 0.10)`.
- `docs/features/role-based-access.md` `### Proxy OIDC` (line 205), the proxy OIDC docs:
  - a "Trust anchor" paragraph covering the three postures (anchor set, missing in
    non-production, missing in production)
  - the new setting, with a recommendation to set it to `true` now
  - the 0.10 default change
- `docs/middleware/security.md:33` mentions `trusted_proxies`. Add a one-line pointer to
  the new setting.
- The rustdoc on `HttpProxyOidcConfig` ("Trusting the proxy" section): add the setting.
- CHANGELOG `### Added`: "**Opt-in step towards a breaking default in 0.10:**
  `require_trust_anchor` … In 0.10 the default becomes `true`, and proxy OIDC without
  `trusted_proxies` or a non-empty `shared_secret` will refuse to start."
- Add a `### Deprecated` line for the warn-only default.

---

## Release (0.9.2)

1. `Cargo.toml` `version = "0.9.2"`, then `cargo update -p axum-conf --precise 0.9.2` (or
   build) to refresh `Cargo.lock`.
2. CHANGELOG: move `[Unreleased]` → `## [0.9.2] - <date>`, and add the link references.
3. Run the full CI matrix locally where possible:
   - `make lint`
   - `cargo test --all-features`
   - `cargo test --lib`
   - `cargo hack clippy --each-feature --no-dev-deps --features tower-http-07 -- -D warnings`
   - `cargo hack check --feature-powerset --depth 2 …`
   - `cargo clippy --all-targets --no-default-features --features tower-http-06 -- -D warnings`
   - `cargo semver-checks check-release` (expect only the 4.1 field addition)
4. Tag `v0.9.2`, then publish.
5. drr-authproxy follow-up: bump to 0.9.2, set `require_trust_anchor = true`, and add the
   refresh-failure alert. That closes OBS-4, OBS-5 and SEC-10 on their side.

## Decisions (confirmed 2026-12-03)
1. **Semver (4.1):** ship the new public field in 0.9.2. Make `HttpProxyOidcConfig`
   `#[non_exhaustive]` in 0.10, and note this in the CHANGELOG.
2. **`no_refresh_token` (2.1):** counts as a refresh failure, under its own `reason`
   label.
3. **CORS warning (1.1):** also skipped when CORS is excluded in `[http.middleware]`.
