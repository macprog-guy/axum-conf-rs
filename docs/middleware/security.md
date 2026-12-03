# Security Middleware

This guide covers security-focused middleware: client IP resolution, allowed hosts, rate limiting, authentication, CORS, and security headers.

## Client IP Behind Proxies

Behind an ingress or load balancer, every request's TCP peer is the proxy. Tell axum-conf which
proxies to trust and where they put the client address:

```toml
[http.client_ip]
source = "x-forwarded-for"           # "forwarded" (RFC 7239), "x-real-ip", or "peer" (default)
trusted_proxies = ["10.0.0.0/8"]     # CIDR ranges of your proxies
max_hops = 2                         # trusted proxies to walk through (default 1)
```

Headers are only read when the TCP peer is a trusted proxy. The list is walked **from the
right**, skipping trusted proxies (at most `max_hops`); the first untrusted address is the
client. The left-most entry is never trusted on its own, because any client can send it. A
missing or malformed header falls back to the peer.

The result keys the per-IP rate limiter, is recorded as `client_ip` on the request span, and is
available to handlers:

```rust
use axum_conf::ClientIp;

async fn whoami(ClientIp(ip): ClientIp) -> String {
    ip.to_string()
}
```

`[http.proxy_oidc] trusted_proxies` is separate: it decides whether identity headers from the
**peer** are trusted, and it uses the same CIDR matching. Set `[http.proxy_oidc]
require_trust_anchor = true` to refuse to start without a trust anchor (default `true` in 0.10).

## Allowed Hosts

Reject requests addressed to any other host (DNS rebinding, `Host` header injection into
generated links):

```toml
[http]
allowed_hosts = ["app.example.com", "*.example.com"]   # empty = disabled (default)
allowed_hosts_exempt_paths = ["/status"]                # extra exemptions
```

- Exact names, IP literals, or `*.example.com` for any subdomain (not the apex).
- The port and a trailing dot are ignored; matching is case-insensitive.
- The liveness and readiness routes are always exempt, since Kubernetes probes use the pod IP
  as the host, and so is `/metrics` when it is served on the main port.
- `X-Forwarded-Host` is honoured only from a peer in `[http.client_ip] trusted_proxies`.
- Rejected requests get `400 Bad Request` and a WARN log with the (truncated) host. The check
  runs before rate limiting, so rejected requests do not use up anyone's tokens.

## Rate Limiting

Per-IP rate limiting protects against abuse and DDoS attacks.

### Configuration

```toml
[http]
max_requests_per_sec = 100  # Requests per second per IP
```

### Behavior

- Uses token bucket algorithm
- Tracks requests per client IP (the TCP peer, or the resolved client behind trusted proxies;
  see [Client IP Behind Proxies](#client-ip-behind-proxies))
- Returns `429 Too Many Requests` when exceeded
- Resets each second

### Test Rate Limiting

```bash
# Send many requests quickly
for i in {1..150}; do
  curl -s -o /dev/null -w "%{http_code}\n" http://localhost:3000/
done

# Output shows 200s, then 429s when limit exceeded
```

### Disable for Development

```toml
[http]
max_requests_per_sec = 0  # 0 = disabled
```

### Disable via Middleware Config

```toml
[http.middleware]
exclude = ["rate-limiting"]
```

## Authentication

See dedicated guides:
- [Keycloak/OIDC](../features/keycloak.md) - JWT authentication
- [Basic Auth](../features/basic-auth.md) - Username/password and API keys

## CORS (Cross-Origin Resource Sharing)

Controls which domains can make browser requests to your API.

### Permissive CORS (Development)

```toml
# No CORS config = allow all origins in development
[http]
bind_port = 3000
```

### Restrictive CORS (Production)

```toml
[http.cors]
allow_credentials = true
allowed_origins = [
    "https://app.example.com",
    "https://admin.example.com"
]
allowed_methods = [
    "GET",
    "POST",
    "PUT",
    "DELETE",
    "PATCH"
]
allowed_headers = [
    "content-type",
    "authorization",
    "x-request-id"
]
exposed_headers = [
    "x-request-id"
]
max_age = "1h"  # Preflight cache duration
```

### CORS Options

| Option | Description | Default |
|--------|-------------|---------|
| `allow_credentials` | Allow cookies/auth | `false` |
| `allowed_origins` | List of allowed origins | All origins |
| `allowed_methods` | Allowed HTTP methods | Common methods |
| `allowed_headers` | Headers client can send | Common headers |
| `exposed_headers` | Headers client can read | None |
| `max_age` | Preflight cache time | `0` |

### CORS Preflight

Browser sends OPTIONS request before actual request:

```bash
# Preflight request
curl -X OPTIONS \
  -H "Origin: https://app.example.com" \
  -H "Access-Control-Request-Method: POST" \
  -H "Access-Control-Request-Headers: content-type" \
  http://localhost:3000/api/data

# Response headers
# Access-Control-Allow-Origin: https://app.example.com
# Access-Control-Allow-Methods: POST
# Access-Control-Allow-Headers: content-type
# Access-Control-Max-Age: 3600
```

### Debugging CORS

```bash
# Test with browser-like request
curl -v -X POST \
  -H "Origin: https://app.example.com" \
  -H "Content-Type: application/json" \
  http://localhost:3000/api/data

# Check response headers for:
# Access-Control-Allow-Origin: https://app.example.com
```

## Security Headers (Helmet)

Automatically adds security-related HTTP headers.

### Configuration

```toml
[http]
x_content_type_nosniff = true  # X-Content-Type-Options: nosniff
x_frame_options = "DENY"       # X-Frame-Options header
```

### X-Frame-Options Values

| Value | Effect |
|-------|--------|
| `"DENY"` | Page cannot be framed (default) |
| `"SAMEORIGIN"` | Can be framed by same origin |
| `"https://example.com"` | Can be framed by specific URL |

### Response Headers Added

```
X-Content-Type-Options: nosniff
X-Frame-Options: DENY
```

### Verify Headers

```bash
curl -I http://localhost:3000/

# HTTP/1.1 200 OK
# x-content-type-options: nosniff
# x-frame-options: DENY
# ...
```

## Sensitive Headers

Prevents sensitive headers from appearing in logs.

### Default Behavior

The `Authorization` header is automatically marked as sensitive and redacted in logs:

```
2024-01-15 10:30:00 INFO request: method=POST path=/api headers={authorization: [REDACTED]}
```

### Configuration

This is enabled by default and cannot be configured. The following headers are protected:
- `Authorization`

## Security Best Practices

### Production Checklist

```toml
[http]
# Rate limiting
max_requests_per_sec = 1000

# Security headers
x_content_type_nosniff = true
x_frame_options = "DENY"

# HTTPS redirect (in reverse proxy)

[http.cors]
# Explicit allowed origins
allowed_origins = ["https://app.example.com"]
allow_credentials = true

# Explicit allowed methods
allowed_methods = ["GET", "POST", "PUT", "DELETE"]

# Explicit allowed headers
allowed_headers = ["content-type", "authorization"]
```

### Common Security Issues

**Issue: CORS allows all origins in production**
```toml
# BAD: No CORS config = permissive
[http]
bind_port = 8080

# GOOD: Explicit origins
[http.cors]
allowed_origins = ["https://app.example.com"]
```

**Issue: Rate limiting disabled**
```toml
# BAD: No protection
max_requests_per_sec = 0

# GOOD: Reasonable limit
max_requests_per_sec = 1000
```

**Issue: Weak X-Frame-Options**
```toml
# QUESTIONABLE: Allow framing
x_frame_options = "SAMEORIGIN"

# BETTER: Deny framing unless needed
x_frame_options = "DENY"
```

## Next Steps

- [Authentication](../features/keycloak.md) - Add user authentication
- [Observability](observability.md) - Logging and metrics
- [Troubleshooting](../troubleshooting.md) - Common issues
