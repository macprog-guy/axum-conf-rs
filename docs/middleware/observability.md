# Observability Middleware

This guide covers logging, metrics, tracing, and request correlation for monitoring your service.

## Request Logging

All requests are logged with structured data.

### Log Formats

Configure the log format:

```toml
[logging]
format = "json"  # json, compact, pretty, or default
```

### Format Examples

**JSON (Production)**
```json
{"timestamp":"2024-01-15T10:30:00.123Z","level":"INFO","target":"axum_conf","message":"request","method":"POST","path":"/api/users","status":201,"duration_ms":45,"request_id":"0193ce12-3456-7890-abcd-ef1234567890"}
```

**Compact (Development)**
```
2024-01-15T10:30:00.123Z  INFO axum_conf: POST /api/users 201 45ms req_id=0193ce12-...
```

**Pretty (Development)**
```
  2024-01-15T10:30:00.123456Z
    INFO axum_conf
    at src/fluent/mod.rs:123
    in axum_conf::fluent::logging
    method: POST
    path: /api/users
    status: 201
    duration_ms: 45
    request_id: 0193ce12-3456-7890-abcd-ef1234567890
```

**Default**
```
2024-01-15T10:30:00.123456Z  INFO axum_conf: POST /api/users -> 201 (45ms)
```

### Query Strings Are Not Logged

Every request runs inside an `http_request` span with `method`, `uri`, `request_id` and
`user` fields, and every event emitted inside the span (including WARN lines from your
handlers) inherits them. Query strings routinely carry secrets — the OIDC callback's
authorization `code`, Datastar's `?datastar=` signals — so by default `uri` holds the
**path only**.

```toml
[logging]
log_query = "none"   # default: path only
# log_query = "keys" # path in `uri`, parameter names in `query_keys` (e.g. "code,state"), no values
# log_query = "full" # full URI with the query (debugging only; warns at startup in production)
```

### Log Levels with RUST_LOG

Control log verbosity:

```bash
# Show only errors
RUST_LOG=error cargo run

# Show info and above
RUST_LOG=info cargo run

# Show debug for your crate only
RUST_LOG=my_service=debug,axum_conf=info cargo run

# Show trace for specific module
RUST_LOG=my_service::handlers=trace cargo run

# Complex filter
RUST_LOG=warn,my_service=debug,axum_conf=info,sqlx=warn cargo run
```

### Log Levels

| Level | When to Use |
|-------|-------------|
| `error` | Things that should never happen |
| `warn` | Unexpected but handled situations |
| `info` | Important lifecycle events (default) |
| `debug` | Detailed operational information |
| `trace` | Very verbose, per-request details |

## Prometheus Metrics

Automatically exposes metrics at `/metrics`.

### Default Metrics

```bash
curl http://localhost:3000/metrics
```

Output:
```
# HELP axum_conf_http_requests_total Total number of HTTP requests
# TYPE axum_conf_http_requests_total counter
axum_conf_http_requests_total{method="GET",path="/api/users",status="200"} 1523

# HELP axum_conf_http_request_duration_seconds HTTP request duration
# TYPE axum_conf_http_request_duration_seconds histogram
axum_conf_http_request_duration_seconds_bucket{method="GET",path="/api/users",le="0.005"} 1200
axum_conf_http_request_duration_seconds_bucket{method="GET",path="/api/users",le="0.01"} 1450
axum_conf_http_request_duration_seconds_bucket{method="GET",path="/api/users",le="0.025"} 1510
axum_conf_http_request_duration_seconds_bucket{method="GET",path="/api/users",le="0.05"} 1520
axum_conf_http_request_duration_seconds_bucket{method="GET",path="/api/users",le="0.1"} 1523
axum_conf_http_request_duration_seconds_bucket{method="GET",path="/api/users",le="+Inf"} 1523
axum_conf_http_request_duration_seconds_sum{method="GET",path="/api/users"} 4.523
axum_conf_http_request_duration_seconds_count{method="GET",path="/api/users"} 1523

# HELP axum_conf_http_response_size_bytes HTTP response body size
# TYPE axum_conf_http_response_size_bytes histogram
axum_conf_http_response_size_bytes_bucket{method="GET",path="/api/users",le="100"} 50
axum_conf_http_response_size_bytes_bucket{method="GET",path="/api/users",le="1000"} 1400
axum_conf_http_response_size_bytes_bucket{method="GET",path="/api/users",le="+Inf"} 1523
```

### Configure Metrics Route

```toml
[http]
metrics_route = "/prometheus"  # Default: "/metrics"
with_metrics = true            # Default: true
```

### Disable Metrics

```toml
[http]
with_metrics = false
```

Or via middleware:

```toml
[http.middleware]
exclude = ["metrics"]
```

### Histogram Buckets

Every histogram recorded through the `metrics` facade (`metrics::histogram!`) renders as a true
Prometheus histogram (`_bucket{le=…}`) using default buckets in seconds:
`[0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1, 2.5, 5, 10]`. The built-in response-body-size
histogram gets byte-scale buckets (64 B to 16 MiB). Per-metric overrides still win.

```toml
[http]
metrics_default_buckets = [0.001, 0.01, 0.1, 1.0]  # replace the default set
# metrics_default_buckets = []                     # render as summaries (pre-0.9 output)

[[http.metrics_buckets]]
metric  = "queue_wait_seconds"
buckets = [0.1, 1.0, 10.0, 60.0]
```

### A Separate Metrics Port

Serve the scrape endpoint on its own listener so it is not exposed on the public port:

```toml
[http]
bind_port = 8080
metrics_bind_addr = "0.0.0.0:9090"
```

`start()` binds both listeners and drains them together on shutdown. The main port answers
`404` for `/metrics`; `metrics_basic_auth` still applies on the metrics port. If you serve the
router yourself with `into_inner()`, call `take_metrics_router()` first and bind it yourself.

Restrict the port to your monitoring namespace with a `NetworkPolicy` (see
[Kubernetes deployment](../kubernetes/deployment.md)).

### Testing With Metrics

The recorder is process-global, so tests used to turn metrics off. Use
`axum_conf::testing::LocalMetrics` instead: it installs a recorder as the current thread's
default (nothing global), and `with_metrics_handle` serves `/metrics` from it.

```rust
use axum_conf::{FluentRouter, testing::LocalMetrics};

#[tokio::test] // the default current-thread runtime
async fn records_requests() {
    let mut config = test_config();
    config.http.with_metrics = true;
    let metrics = LocalMetrics::new(&config.http);

    let app = FluentRouter::without_state(config)?
        .route("/hello", get(hello))
        .with_metrics_handle(metrics.handle())
        .setup_middleware()
        .await?
        .into_inner();
    // ... send requests with app.oneshot(...) ...
    assert!(metrics.render().contains("http_requests_total"));
}
```

Only metrics recorded on the test's thread are captured; tasks spawned onto other threads are
not.

### Install the Recorder Up Front

`Config::install_metrics()` installs the Prometheus recorder immediately and returns the
metrics layer and handle, for example to record metrics before the router is built:

```rust
let (layer, handle) = config.install_metrics().expect("metrics enabled");
metrics::counter!("startup_total").increment(1);
```

The recorder is installed once per process. `setup_metrics()` (and so `setup_middleware()`)
reuses it, and any later call reuses it too. If a later call has different `metrics_buckets`,
`metrics_default_buckets`, `metrics_global_labels`, `metrics_idle_timeout` or
`metrics_upkeep_timeout`, a warning is logged
and the first call's settings stay in effect. It returns `None` when `with_metrics = false`, and
must be called from within a Tokio runtime.

### OIDC Session Refresh Metrics

With the authorization-code flow (`[http.oidc] redirect_uri` set), expired sessions are
refreshed transparently, and a failed refresh silently logs the user out. These counters make
that visible. They need both the `metrics` and `keycloak` features, and are only described
(`# HELP` / `# TYPE`) in code-flow mode.

| Metric | Labels | Meaning |
| --- | --- | --- |
| `axum_conf_oidc_refresh_failures_total` | `reason` | Refresh attempts that ended the session |
| `axum_conf_oidc_refresh_success_total` | none | Refreshes that succeeded |

`reason` is a closed set:

| reason | When |
| --- | --- |
| `invalid_grant` | The IdP rejected the refresh token (expired or revoked) |
| `idp_error` | Any other OAuth error, an unparseable response, or a non-2xx status |
| `transport` | The IdP could not be reached (connect, TLS, timeout) |
| `not_configured` | The provider advertises no token endpoint |
| `id_token_invalid` | Refresh succeeded but the new ID token failed signature re-verification |
| `no_refresh_token` | Token expired with no refresh token (or no OIDC client) in the session; not an IdP failure, filter it out if unwanted |

Each refresh attempt counts as either a success or a failure, never both. Failure ratio:

```promql
sum(rate(axum_conf_oidc_refresh_failures_total[5m]))
/
(sum(rate(axum_conf_oidc_refresh_failures_total[5m])) + sum(rate(axum_conf_oidc_refresh_success_total[5m])))
```

Sample alert for a broken IdP (excluding the benign `no_refresh_token` and `invalid_grant`):

```yaml
- alert: OidcRefreshFailing
  expr: sum(rate(axum_conf_oidc_refresh_failures_total{reason=~"idp_error|transport|not_configured|id_token_invalid"}[5m])) > 0.1
  for: 10m
```

### Kubernetes Scraping

```yaml
apiVersion: v1
kind: Service
metadata:
  name: my-service
  annotations:
    prometheus.io/scrape: "true"
    prometheus.io/port: "9090"   # metrics_bind_addr's port, or the main port without it
    prometheus.io/path: "/metrics"
spec:
  ports:
  - port: 8080
    name: http
  - port: 9090
    name: metrics
```

## Request ID

Every request gets a unique UUIDv7 identifier for tracing.

### Generation

- If `x-request-id` header exists, that value is used
- Otherwise, a UUIDv7 is generated (time-ordered, unique)

### Access in Handlers

```rust
use axum::http::HeaderMap;

async fn handler(headers: HeaderMap) -> String {
    let request_id = headers
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("unknown");

    format!("Request ID: {}", request_id)
}
```

### Response Header

The request ID is included in responses:

```bash
curl -I http://localhost:3000/

# x-request-id: 0193ce12-3456-7890-abcd-ef1234567890
```

### Correlation

Use request IDs to correlate:
- Logs across services
- Traces in distributed systems
- Support tickets to specific requests

## OpenTelemetry Tracing

For distributed tracing, see [OpenTelemetry](../features/opentelemetry.md).

### Quick Setup

```toml
[logging.opentelemetry]
endpoint = "http://localhost:4317"
service_name = "my-service"
```

### Trace Context

axum-conf automatically:
- Extracts W3C Trace Context from incoming requests
- Propagates trace context to downstream calls
- Links spans to the same trace

## Adding Custom Metrics

Add application-specific metrics:

```rust
use prometheus::{Counter, Histogram, register_counter, register_histogram};
use lazy_static::lazy_static;

lazy_static! {
    static ref ORDERS_CREATED: Counter = register_counter!(
        "orders_created_total",
        "Total number of orders created"
    ).unwrap();

    static ref ORDER_VALUE: Histogram = register_histogram!(
        "order_value_dollars",
        "Order value in dollars"
    ).unwrap();
}

async fn create_order(Json(order): Json<Order>) -> impl IntoResponse {
    ORDERS_CREATED.inc();
    ORDER_VALUE.observe(order.total as f64);

    // Create order...
}
```

## Structured Logging in Handlers

Add context to log messages:

```rust
use tracing::{info, warn, error, instrument};

#[instrument(skip(pool))]
async fn get_user(
    State(pool): State<PgPool>,
    Path(id): Path<i32>,
) -> Result<Json<User>> {
    info!(user_id = id, "Fetching user");

    match fetch_user(&pool, id).await {
        Ok(user) => {
            info!(user_id = id, user_name = %user.name, "User found");
            Ok(Json(user))
        }
        Err(e) => {
            warn!(user_id = id, error = %e, "User not found");
            Err(Error::NotFound)
        }
    }
}
```

Output:
```json
{"level":"INFO","message":"Fetching user","user_id":123,"request_id":"0193ce12-..."}
{"level":"INFO","message":"User found","user_id":123,"user_name":"Alice","request_id":"0193ce12-..."}
```

## Next Steps

- [OpenTelemetry](../features/opentelemetry.md) - Distributed tracing
- [Performance Middleware](performance.md) - Timeouts, compression
- [Troubleshooting](../troubleshooting.md) - Debugging tips
